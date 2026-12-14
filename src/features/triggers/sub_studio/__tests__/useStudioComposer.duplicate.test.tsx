/**
 * Re-drawing a live route must not commit a second identical trigger: the
 * engine evaluates every chain row on its own, so two rows run the target
 * twice per completion. These cases pin the composer's door (commitLink),
 * "Save all" (skips blocked drafts and duplicates within its own batch, and
 * reports the count that actually went live).
 */
import { afterEach, beforeEach, describe, it, expect, vi } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import type { DraftLink } from '../libs/studioDraftModel';
import type { LiveRoute } from '../libs/routeCodec';

const createTrigger = vi.fn();
const dryRunTrigger = vi.fn();
const updateTrigger = vi.fn();
const deleteTrigger = vi.fn();
const addToast = vi.fn();

vi.mock('@/api/pipeline/triggers', () => ({
  createTrigger: (...a: unknown[]) => createTrigger(...a),
  dryRunTrigger: (...a: unknown[]) => dryRunTrigger(...a),
  updateTrigger: (...a: unknown[]) => updateTrigger(...a),
  deleteTrigger: (...a: unknown[]) => deleteTrigger(...a),
}));

vi.mock('@/stores/agentStore', () => ({
  useAgentStore: (selector: (s: unknown) => unknown) => selector({ personas: [] }),
}));

vi.mock('@/stores/toastStore', () => ({
  useToastStore: Object.assign(
    (selector: (s: unknown) => unknown) => selector({ addToast }),
    { getState: () => ({ addToast }) },
  ),
}));

vi.mock('../system_ops/useSystemOpStudio', () => ({
  useSystemOpStudio: () => ({ options: [], commitSystemOp: vi.fn() }),
}));

import { useStudioComposer } from '../useStudioComposer';

const link = (id: string, over: Partial<DraftLink> = {}): DraftLink => ({
  id,
  source: { kind: 'persona', personaId: 'src' },
  targetPersonaId: 'dst',
  condition: null,
  ...over,
});

const LIVE: LiveRoute[] = [{
  source: { kind: 'persona', personaId: 'src' },
  targetPersonaId: 'dst',
  condition: null,
  primaryTriggerId: 'trg-live',
  triggerIds: ['trg-live'],
  enabled: true,
  eventType: 'chain_triggered',
  useCaseId: null,
}];

const seedDraft = (links: DraftLink[]) =>
  localStorage.setItem('trigger_studio_draft_v1', JSON.stringify({ version: 1, links }));

beforeEach(() => {
  localStorage.clear();
  createTrigger.mockResolvedValue({ id: 'trg-new' });
  dryRunTrigger.mockResolvedValue({ valid: true, validation: { checks: [] }, simulated_event: null, matched_subscriptions: [] });
  updateTrigger.mockResolvedValue(undefined);
  deleteTrigger.mockResolvedValue(undefined);
});

afterEach(() => {
  vi.clearAllMocks();
});

describe('duplicate route guard', () => {
  it('commitLink refuses a draft equal to a live route', async () => {
    const { result } = renderHook(() => useStudioComposer(undefined, LIVE));
    let ok = true;
    await act(async () => { ok = await result.current.commitLink(link('d1')); });
    expect(ok).toBe(false);
    expect(createTrigger).not.toHaveBeenCalled();
  });

  it('"Save all" skips the duplicate, commits the rest, and reports what it committed', async () => {
    seedDraft([link('dup'), link('other', { condition: 'on_failure' })]);
    const { result } = renderHook(() => useStudioComposer(undefined, LIVE));
    expect(result.current.committableLinks.map((l) => l.id)).toEqual(['other']);

    await act(async () => { await result.current.commitAll(); });

    expect(createTrigger).toHaveBeenCalledTimes(1);
    expect(addToast).toHaveBeenCalledWith(expect.stringContaining('1'), 'success');
  });

  it('"Save all" never commits two identical drafts from one batch', async () => {
    seedDraft([link('a'), link('b')]);
    const { result } = renderHook(() => useStudioComposer(undefined, []));
    expect(result.current.committableLinks).toHaveLength(2);

    await act(async () => { await result.current.commitAll(); });

    expect(createTrigger).toHaveBeenCalledTimes(1);
  });
});
