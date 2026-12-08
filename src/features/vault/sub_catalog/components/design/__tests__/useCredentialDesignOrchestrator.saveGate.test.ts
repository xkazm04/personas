import { describe, it, expect, vi, beforeEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';
import { OAUTH_FIELD } from '../CredentialDesignHelpers';

/**
 * The Save button (`canSaveCredential`) and the save handler must answer the
 * same question. They used to disagree for a provider-OAuth connector with no
 * built-in probe (salesforce): the button was enabled after consent and the
 * handler refused with "Run a successful connection test" while no Test
 * button existed, so a user who completed consent could only Cancel.
 */

const designState = {
  oauthType: null as string | null,
  save: vi.fn(),
};
const healthState = {
  result: null as null | { success: boolean; state?: string; healthcheckConfig?: Record<string, unknown> | null },
  setResult: vi.fn(),
};
const SESSION_VALUES = { [OAUTH_FIELD.SESSION_REF]: 'session-ref-1' };

vi.mock('@/hooks/design/credential/useCredentialDesign', () => ({
  useCredentialDesign: () => ({
    phase: 'preview',
    result: {
      match_existing: null,
      connector: {
        name: 'svc', label: 'Svc', category: 'dev', color: '#000', oauth_type: designState.oauthType,
        fields: [], healthcheck_config: null, services: [], events: [],
      },
      setup_instructions: '',
      summary: '',
    },
    outputLines: [], error: null, isSaving: false,
    savedCredentialId: null, registeredConnectorName: null,
    start: vi.fn(), refine: vi.fn(), save: designState.save, reset: vi.fn(), cancel: vi.fn(), loadTemplate: vi.fn(),
  }),
}));
vi.mock('@/hooks/design/oauth/useOAuthConsent', () => ({
  useOAuthConsent: () => ({
    reset: vi.fn(), completedAt: null, getValues: () => SESSION_VALUES, message: null, isAuthorizing: false, startConsent: vi.fn(),
  }),
}));
vi.mock('@/hooks/design/oauth/useUniversalOAuth', () => ({
  useUniversalOAuth: () => ({
    reset: vi.fn(), completedAt: null, getValues: () => SESSION_VALUES, message: null, isAuthorizing: false, startConsent: vi.fn(),
  }),
}));
vi.mock('@/features/vault/shared/hooks/health/useCredentialHealth', () => ({
  useCredentialHealth: () => ({
    invalidate: vi.fn(), result: healthState.result, isHealthchecking: false,
    setResult: healthState.setResult, checkDesign: vi.fn(),
  }),
}));
vi.mock('@/api/auth/authDetect', () => ({
  detectAuthenticatedServices: vi.fn(() => Promise.resolve([])),
  toAuthDetectionInfo: () => [],
}));

import { useCredentialDesignOrchestrator } from '../useCredentialDesignOrchestrator';

function pressSave() {
  const { result } = renderHook(() => useCredentialDesignOrchestrator());
  const ctx = result.current.contextValue;
  if (!ctx) throw new Error('expected a context value for a preview-phase design');
  act(() => { ctx.onSave({ ...SESSION_VALUES }); });
  return { canSave: ctx.canSaveCredential, saved: designState.save.mock.calls.length > 0 };
}

describe('useCredentialDesignOrchestrator - Save button and handler share one predicate', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    designState.oauthType = null;
    healthState.result = null;
  });

  it('saves a salesforce OAuth connector after consent with no probe to run', () => {
    designState.oauthType = 'salesforce';
    const { canSave, saved } = pressSave();
    expect(canSave).toBe(true);
    expect(saved).toBe(true);
    expect(healthState.setResult).not.toHaveBeenCalled();
  });

  it('a provider with a built-in probe still needs that probe to pass', () => {
    designState.oauthType = 'github';
    const { canSave, saved } = pressSave();
    expect(canSave).toBe(false);
    expect(saved).toBe(false);
    expect(healthState.setResult).toHaveBeenCalledWith(expect.objectContaining({ success: false }));
  });

  it('api key: a skipped probe (no reliable endpoint) saves, and passes its typed outcome', () => {
    healthState.result = { success: false, state: 'unverifiable', healthcheckConfig: null };
    const { canSave, saved } = pressSave();
    expect(canSave).toBe(true);
    expect(saved).toBe(true);
    expect(designState.save.mock.calls[0]![3]).toBe('unverifiable');
  });

  it('api key: a rejected key and an unreached service both keep Save locked', () => {
    for (const state of ['failed', 'unreachable']) {
      vi.clearAllMocks();
      healthState.result = { success: false, state, healthcheckConfig: { endpoint: 'https://x' } };
      const { canSave, saved } = pressSave();
      expect(canSave).toBe(false);
      expect(saved).toBe(false);
    }
  });

  const flows = [
    ['google', 'google'],
    ['provider oauth without a probe', 'salesforce'],
    ['provider oauth with a probe', 'github'],
    ['api key', null],
  ] as const;
  const probes = [
    ['probe passed', { success: true, healthcheckConfig: { endpoint: 'https://x' } }],
    ['no probe', null],
    ['probe skipped', { success: false, state: 'unverifiable', healthcheckConfig: null }],
    ['probe unreachable', { success: false, state: 'unreachable', healthcheckConfig: { endpoint: 'https://x' } }],
  ] as const;

  for (const [flowName, oauthType] of flows) {
    for (const [probeName, probe] of probes) {
      it(`${flowName}, ${probeName}: the button and the handler agree`, () => {
        designState.oauthType = oauthType;
        healthState.result = probe;
        const { canSave, saved } = pressSave();
        expect(saved).toBe(canSave);
      });
    }
  }
});
