import { useState, useEffect, useCallback, useMemo, useRef } from 'react';
import { useCredentialDesign, type CredentialDesignResult } from '@/hooks/design/credential/useCredentialDesign';
import { useOAuthConsent } from '@/hooks/design/oauth/useOAuthConsent';
import { useUniversalOAuth } from '@/hooks/design/oauth/useUniversalOAuth';
import { useCredentialHealth } from '@/features/vault/shared/hooks/health/useCredentialHealth';
import { designProbeOutcome, extractFirstUrl, isSaveReady } from '@/features/vault/sub_catalog/components/design/CredentialDesignHelpers';
import { detectAuthenticatedServices, toAuthDetectionInfo } from '@/api/auth/authDetect';
import type { AuthDetectionInfo } from '@/hooks/design/credential/useCredentialNegotiator';
import type { CredentialDesignContextValue } from '@/features/vault/sub_catalog/components/design/CredentialDesignContext';
import type { CredentialDesignOrchestrator } from './orchestratorTypes';
import { useDesignFields, useFieldValidation } from './orchestratorDerived';
import { buildContextValue } from './orchestratorContext';
import { silentCatch } from '@/lib/silentCatch';
import { useTranslation } from '@/i18n/useTranslation';

export type { CredentialDesignOrchestrator } from './orchestratorTypes';

/**
 * Composes useCredentialDesign, useOAuthConsent, useUniversalOAuth, and
 * useCredentialHealth into a single orchestrator that returns a ready-made
 * CredentialDesignContextValue plus the extra state the modal needs.
 */
export function useCredentialDesignOrchestrator(): CredentialDesignOrchestrator {
  const { t, tx } = useTranslation();
  const design = useCredentialDesign();
  const oauth = useOAuthConsent();
  const universalOAuth = useUniversalOAuth();
  const health = useCredentialHealth('design');

  const [instruction, setInstruction] = useState('');
  const [credentialName, setCredentialName] = useState('');
  const [negotiatorValues, setNegotiatorValues] = useState<Record<string, string>>({});
  const [refinementCount, setRefinementCount] = useState(0);
  const lastResultRef = useRef<CredentialDesignResult | null>(null);

  useEffect(() => {
    if (design.result) lastResultRef.current = design.result;
  }, [design.result]);

  // -- Prefetch auth detections during analyzing phase so results are
  //    warm-cached by the time the user opens the NegotiatorPanel. The
  //    backend has a 5-minute cache (AUTH_DETECT_CACHE_TTL), so even if
  //    the user takes a while in preview the results stay fresh. --
  const [prefetchedAuthDetections, setPrefetchedAuthDetections] = useState<AuthDetectionInfo[] | undefined>(undefined);
  const authPrefetchedRef = useRef(false);
  useEffect(() => {
    if (design.phase !== 'analyzing' && design.phase !== 'preview') return;
    if (authPrefetchedRef.current) return;
    authPrefetchedRef.current = true;
    let cancelled = false;
    detectAuthenticatedServices()
      .then((detections) => {
        if (cancelled) return;
        setPrefetchedAuthDetections(toAuthDetectionInfo(detections));
      })
      .catch((err) => {
        // Auth-detection prefetch is best-effort — surface a Sentry breadcrumb
        // and degrade to an empty list so the negotiator panel can still open.
        silentCatch('useCredentialDesignOrchestrator:detectAuthenticatedServices')(err);
        if (!cancelled) setPrefetchedAuthDetections([]);
      });
    return () => { cancelled = true; };
  }, [design.phase]);

  // -- Derive OAuth status message --
  const oauthStatusMessage = useMemo(() => {
    const oMsg = oauth.message;
    const uMsg = universalOAuth.message;
    if (!oMsg && !uMsg) return null;
    if (!oMsg) return uMsg;
    if (!uMsg) return oMsg;
    return uMsg;
  }, [oauth.message, universalOAuth.message]);

  // -- Auto-set credential name --
  useEffect(() => {
    if (design.phase === 'preview' && design.result) {
      const label = design.result.connector.label;
      setCredentialName((prev) => prev || tx(t.vault.credential_forms.credential_suffix, { name: label }));
    }
  }, [design.phase, design.result, tx, t.vault.credential_forms.credential_suffix]);

  // -- Derived values --
  const { fields, flow, effectiveFields, requiredCount, optionalCount } = useDesignFields(design.result);
  const firstSetupUrl = extractFirstUrl(design.result?.setup_instructions);

  const mergedOAuthValues = useMemo(
    () => ({ ...oauth.getValues(), ...universalOAuth.getValues(), ...negotiatorValues }),
    [oauth, universalOAuth, negotiatorValues],
  );

  const { canSaveCredential } = useFieldValidation(effectiveFields, mergedOAuthValues, flow, health.result);

  // -- Handlers --
  const start = useCallback(
    (override?: string) => {
      const text = (override ?? instruction).trim();
      if (!text) return;
      design.start(text);
    },
    [instruction, design],
  );

  const handleSave = useCallback(
    (values: Record<string, string>) => {
      const hcConfig = health.result?.healthcheckConfig ?? null;
      const fallback = tx(t.vault.credential_forms.credential_suffix, {
        name: design.result?.connector.label ?? '',
      });
      // One predicate decides both the Save button (`canSaveCredential`) and
      // this handler. A second, stricter rule here left a provider-OAuth
      // connector with no built-in probe (e.g. salesforce) with an enabled
      // Save that always refused and no test to run. For the OAuth flows the
      // session ref stands in for "refresh token captured"; the backend
      // redeems it into the real token at save time.
      if (!isSaveReady(flow, values, health.result, hcConfig)) {
        health.setResult({
          success: false,
          message: t.vault.credential_forms.healthcheck_required,
        });
        return;
      }
      const name = credentialName.trim() || fallback;
      // The typed outcome, not the boolean: the save asks the backend to
      // re-verify only a `verified` probe and records `unverifiable` as such.
      design.save(name, values, hcConfig, designProbeOutcome(health.result));
    },
    [health, tx, t.vault.credential_forms.credential_suffix, t.vault.credential_forms.healthcheck_required, design, flow, credentialName],
  );

  const handleHealthcheck = useCallback(
    async (values: Record<string, string>) => {
      if (!design.result) return;
      await health.checkDesign(
        instruction.trim() || design.result.connector.label,
        design.result.connector as unknown as Record<string, unknown>,
        values,
      );
    },
    [design.result, health, instruction],
  );

  const handleValuesChanged = useCallback(
    (_key: string, _value: string) => {
      health.invalidate();
      // A completed consent is bound to the values it ran with: its session
      // ref redeems that client's tokens at save, so any edit drops it (both
      // flows, as the catalog form's onValuesChanged does).
      if (oauth.completedAt) oauth.reset();
      if (universalOAuth.completedAt) universalOAuth.reset();
    },
    [health, oauth, universalOAuth],
  );

  const handleOAuthConsent = useCallback(
    (values: Record<string, string>) => {
      if (flow.kind === 'provider_oauth') {
        const clientId = values.client_id?.trim();
        const clientSecret = values.client_secret?.trim();
        if (!clientId) return;
        universalOAuth.startConsent({
          providerId: flow.providerId,
          clientId,
          clientSecret: clientSecret || undefined,
          scopes: values.scopes?.trim() ? values.scopes.trim().split(/\s+/) : undefined,
        });
      } else {
        oauth.startConsent(design.result?.connector.name || 'google', values);
      }
    },
    [flow, universalOAuth, oauth, design.result?.connector.name],
  );

  const handleReset = useCallback(() => {
    design.reset();
    health.invalidate();
    // Cancelling the preview must not leak this connector's name, captured
    // values or consent into whatever the next design produces.
    setCredentialName('');
    setNegotiatorValues({});
    oauth.reset();
    universalOAuth.reset();
  }, [design, health, oauth, universalOAuth]);

  const handleRefine = useCallback(() => {
    const preserved = instruction;
    design.reset();
    setInstruction(preserved);
    setCredentialName('');
    health.invalidate();
    setNegotiatorValues({});
  }, [instruction, design, health]);

  const startRefinement = useCallback(
    (refinementText: string) => {
      const text = refinementText.trim();
      if (!text) return;
      const prev = lastResultRef.current;
      const contextParts: string[] = [];
      if (prev) {
        contextParts.push(
          `Previously designed "${prev.connector.label}" (${prev.connector.name}) ` +
          `with fields: ${prev.connector.fields.map((f) => f.key).join(', ')}.`,
        );
        if (prev.summary) contextParts.push(`Summary: ${prev.summary}`);
      }
      if (instruction.trim()) {
        contextParts.push(`Original request: ${instruction.trim()}`);
      }
      contextParts.push(`Refinement: ${text}`);
      const enriched = contextParts.join('\n');
      setCredentialName('');
      health.invalidate();
      setNegotiatorValues({});
      oauth.reset();
      universalOAuth.reset();
      setRefinementCount((c) => c + 1);
      setInstruction(enriched);
      design.refine(enriched);
    },
    [instruction, health, oauth, universalOAuth, design],
  );

  const handleNegotiatorValues = useCallback(
    (values: Record<string, string>) => {
      setNegotiatorValues(values);
      health.invalidate();
    },
    [health],
  );

  const resetAll = useCallback(() => {
    design.reset();
    oauth.reset();
    universalOAuth.reset();
    health.invalidate();
    setInstruction('');
    setCredentialName('');
    setNegotiatorValues({});
    setRefinementCount(0);
    lastResultRef.current = null;
    authPrefetchedRef.current = false;
    setPrefetchedAuthDetections(undefined);
  }, [design, oauth, universalOAuth, health]);

  const loadTemplate = useCallback(
    (template: CredentialDesignResult, initialValues?: Record<string, string>) => {
      design.loadTemplate(template);
      // Same slot the negotiator's captured values use: it feeds the preview
      // form's initialValues and the required-field check, so an import's
      // values land in the form instead of being retyped.
      setNegotiatorValues(initialValues ?? {});
    },
    [design],
  );

  // -- Context value --
  const contextValue: CredentialDesignContextValue | null = design.result
    ? buildContextValue({
        result: design.result,
        fields,
        effectiveFields,
        requiredCount,
        optionalCount,
        firstSetupUrl,
        credentialName,
        onCredentialNameChange: setCredentialName,
        flow,
        mergedOAuthValues,
        isAuthorizingOAuth: oauth.isAuthorizing || universalOAuth.isAuthorizing,
        oauthConsentCompletedAt: oauth.completedAt || universalOAuth.completedAt,
        isHealthchecking: health.isHealthchecking,
        healthcheckResult: health.result,
        oauthStatusMessage,
        canSaveCredential,
        lastSuccessfulTestAt: health.result?.lastSuccessfulTestAt ?? null,
        isSaving: design.isSaving,
        saveError: design.error,
        onSave: handleSave,
        onOAuthConsent: handleOAuthConsent,
        onHealthcheck: handleHealthcheck,
        onValuesChanged: handleValuesChanged,
        onReset: handleReset,
        onRefine: handleRefine,
        onNegotiatorValues: handleNegotiatorValues,
        prefetchedAuthDetections,
      })
    : null;

  return {
    contextValue,
    phase: design.phase,
    outputLines: design.outputLines,
    error: design.error,
    savedCredentialId: design.savedCredentialId,
    registeredConnectorName: design.registeredConnectorName,
    instruction,
    setInstruction,
    credentialName,
    start,
    cancel: design.cancel,
    resetAll,
    startRefinement,
    refinementCount,
    loadTemplate,
    invalidateHealth: health.invalidate,
  };
}
