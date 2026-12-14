import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import type { DesignUseCase } from '@/lib/types/frontendTypes';
import type { Recipe } from '../../types';

const mocks = vi.hoisted(() => ({
  applyPersonaOp: vi.fn(),
  fetchDetail: vi.fn(),
  syncCapabilityParameters: vi.fn(),
  addToast: vi.fn(),
  toastCatchError: vi.fn(),
  mintRecipeCharter: vi.fn(),
  retireRecipeCharters: vi.fn(),
  useCases: [] as DesignUseCase[],
}));

vi.mock('@/api/agents/responsibilities', () => ({
  mintRecipeCharter: mocks.mintRecipeCharter,
  retireRecipeCharters: mocks.retireRecipeCharters,
}));

vi.mock('../parameterCoverage', () => ({
  getRecipeParameterCoverage: () => Promise.resolve(null),
  coverageGap: () => null,
}));

vi.mock('@/stores/agentStore', () => {
  const state = {
    personas: [{ id: 'p1', design_context: null }],
    selectedPersona: { id: 'p1', design_context: null },
    applyPersonaOp: mocks.applyPersonaOp,
    fetchDetail: mocks.fetchDetail,
  };
  return {
    useAgentStore: Object.assign(
      (selector: (value: typeof state) => unknown) => selector(state),
      { getState: () => state },
    ),
  };
});

vi.mock('@/stores/toastStore', () => ({
  useToastStore: { getState: () => ({ addToast: mocks.addToast }) },
}));

// The mutator reads design_context through this module (it used to be
// `sub_lab/use-cases/UseCasesList`; a mock of that path no longer applied).
vi.mock('@/features/agents/shared/designContext', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/features/agents/shared/designContext')>()),
  parseDesignContext: () => ({ useCases: mocks.useCases }),
  serializeDesignContext: JSON.stringify,
}));

vi.mock('@/api/agents/personaParameters', () => ({
  syncCapabilityParameters: mocks.syncCapabilityParameters,
}));

vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({
    t: { recipes_catalog: {
      adopted_toast: '{title} adopted',
      removed_toast: '{title} removed',
      already_adopted_toast: '{title} already adopted',
      adopted_charter_failed_toast: '{title} adopted, charter failed',
      removed_charter_failed_toast: '{title} removed, charter failed',
    } },
    tx: (template: string, values: { title: string }) => template.replace('{title}', values.title),
  }),
}));

vi.mock('@/lib/silentCatch', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/silentCatch')>()),
  toastCatch: () => (err: unknown) => mocks.toastCatchError(err),
  silentCatch: () => () => {},
  silentCatchNull: () => () => null,
}));

import { recipeToUseCase, useAdoption } from '../useAdoption';

const recipe: Recipe = {
  id: 'r1', slug: 'recipe', name: 'Recipe', summary: '', description: '',
  category: 'automation', requiredConnectors: [], optionalConnectors: [],
  bindings: [], isBuiltin: true, version: '1.0.0', publishedAt: '', author: '', tags: [],
  template: {
    title: 'Recipe', description: '', capabilitySummary: '', category: 'automation',
    toolHints: [], notificationChannelTypes: [], promptTemplate: '',
  },
};

describe('useAdoption failed design_context writes', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.applyPersonaOp.mockRejectedValue(new Error('write failed'));
    mocks.syncCapabilityParameters.mockResolvedValue(undefined);
    mocks.fetchDetail.mockResolvedValue(undefined);
    mocks.useCases = [];
  });

  it('does not report adoption or sync parameters after a failed write', async () => {
    const { result } = renderHook(() => useAdoption());
    let adopted: Awaited<ReturnType<typeof result.current.adopt>> = null;
    await act(async () => { adopted = await result.current.adopt('p1', recipe, {}); });

    expect(mocks.applyPersonaOp).toHaveBeenCalledTimes(1);
    expect(adopted).toBeNull();
    expect(mocks.toastCatchError).toHaveBeenCalledWith(expect.objectContaining({ message: 'write failed' }));
    expect(mocks.addToast).not.toHaveBeenCalledWith('Recipe adopted', 'success');
    expect(mocks.syncCapabilityParameters).not.toHaveBeenCalled();
    expect(mocks.fetchDetail).not.toHaveBeenCalled();
  });

  it('does not report removal or sync parameters after a failed write', async () => {
    mocks.useCases = [recipeToUseCase(recipe, {})];
    const { result } = renderHook(() => useAdoption());
    let removed = true;
    await act(async () => { removed = await result.current.remove('p1', recipe); });

    expect(mocks.applyPersonaOp).toHaveBeenCalledTimes(1);
    expect(removed).toBe(false);
    expect(mocks.toastCatchError).toHaveBeenCalledWith(expect.objectContaining({ message: 'write failed' }));
    expect(mocks.addToast).not.toHaveBeenCalledWith('Recipe removed', 'success');
    expect(mocks.syncCapabilityParameters).not.toHaveBeenCalled();
    expect(mocks.fetchDetail).not.toHaveBeenCalled();
    expect(mocks.retireRecipeCharters).not.toHaveBeenCalled();
  });

  it('mints no charter after a failed write', async () => {
    const { result } = renderHook(() => useAdoption());
    await act(async () => { await result.current.adopt('p1', recipe, {}); });
    expect(mocks.mintRecipeCharter).not.toHaveBeenCalled();
  });
});

describe('useAdoption charter minting', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.applyPersonaOp.mockResolvedValue(undefined);
    mocks.syncCapabilityParameters.mockResolvedValue(undefined);
    mocks.fetchDetail.mockResolvedValue(undefined);
    mocks.mintRecipeCharter.mockResolvedValue({ id: 'resp_1' });
    mocks.retireRecipeCharters.mockResolvedValue(1);
    mocks.useCases = [];
  });

  it('mints the charter for the appended use case before syncing parameters', async () => {
    const { result } = renderHook(() => useAdoption());
    let ucId: string | undefined;
    await act(async () => { ucId = (await result.current.adopt('p1', recipe, {}))?.useCaseId; });

    expect(ucId).toBeDefined();
    expect(mocks.mintRecipeCharter).toHaveBeenCalledWith('p1', ucId);
    expect(mocks.mintRecipeCharter.mock.invocationCallOrder[0]).toBeLessThan(
      mocks.syncCapabilityParameters.mock.invocationCallOrder[0],
    );
    expect(mocks.addToast).toHaveBeenCalledWith('Recipe adopted', 'success');
  });

  it('re-adopt re-mints idempotently for the existing use case (heals a failed mint)', async () => {
    const prior = recipeToUseCase(recipe, {});
    mocks.useCases = [prior];
    const { result } = renderHook(() => useAdoption());
    await act(async () => { await result.current.adopt('p1', recipe, {}); });

    expect(mocks.mintRecipeCharter).toHaveBeenCalledWith('p1', prior.id);
    expect(mocks.addToast).toHaveBeenCalledWith('Recipe already adopted', 'warning');
  });

  it('reports a failed mint as a warning, not a success', async () => {
    mocks.mintRecipeCharter.mockRejectedValue(new Error('mint failed'));
    const { result } = renderHook(() => useAdoption());
    await act(async () => { await result.current.adopt('p1', recipe, {}); });

    expect(mocks.addToast).toHaveBeenCalledWith('Recipe adopted, charter failed', 'warning');
    expect(mocks.addToast).not.toHaveBeenCalledWith('Recipe adopted', 'success');
  });

  it('remove retires the recipe charters and reports a failure as a warning', async () => {
    mocks.useCases = [recipeToUseCase(recipe, {})];
    const { result } = renderHook(() => useAdoption());
    await act(async () => { await result.current.remove('p1', recipe); });
    expect(mocks.retireRecipeCharters).toHaveBeenCalledWith('p1', 'r1');
    expect(mocks.addToast).toHaveBeenCalledWith('Recipe removed', 'success');

    vi.clearAllMocks();
    mocks.retireRecipeCharters.mockRejectedValue(new Error('retire failed'));
    await act(async () => { await result.current.remove('p1', recipe); });
    expect(mocks.addToast).toHaveBeenCalledWith('Recipe removed, charter failed', 'warning');
  });
});
