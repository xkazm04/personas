import { act, renderHook, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

import type { Standup } from '@/lib/bindings/Standup';

const api = vi.hoisted(() => ({
  standupCurrent: vi.fn(),
  standupEnd: vi.fn(),
  standupEvents: vi.fn(async () => []),
  standupForecast: vi.fn(async () => []),
  hostUtilizationSeries: vi.fn(async () => []),
  standupOpen: vi.fn(),
  standupArm: vi.fn(),
  standupDiscuss: vi.fn(),
  standupSetAwayRules: vi.fn(),
  standupUpdateItem: vi.fn(),
}));
const listeners = vi.hoisted(() => ({ updated: [] as (() => void)[] }));

vi.mock('@/api/companion/standup', () => api);
vi.mock('@/api/devTools/devTools', () => ({ listProjects: vi.fn(async () => [{ id: 'p1', name: 'alpha' }]) }));
vi.mock('@/stores/agentStore', () => ({ useAgentStore: (sel: (s: { personas: never[] }) => unknown) => sel({ personas: [] }) }));
vi.mock('@/lib/eventRegistry', () => ({
  EventName: { STANDUP_UPDATED: 'standup://updated' },
  typedListen: vi.fn(async (_name: string, handler: () => void) => {
    listeners.updated.push(handler);
    return () => undefined;
  }),
}));

import { lifeOf } from '../../model/buildView';
import { useStandupLive } from '../useStandupLive';

const REPORT = {
  sinceMs: 2_000,
  projects: [{ projectId: 'p1', moved: [{ sha: 'abc', summary: 'fix: one' }], running: 0, parked: [], nextDecide: undefined }],
  createdAgents: [],
};

const standup = (status: Standup['status'], report?: Standup['report']): Standup => ({
  id: 'stu_1', revision: 1, status, deviceId: 'dev-1', openedAt: 1_000, armedAt: 2_000,
  endedAt: status === 'ended' ? 5_000 : undefined, plan: { items: [] },
  awayRules: { delegate: [], park: [], pushTargets: [] }, report,
});

describe('useStandupLive: the ended standup stays on the page', () => {
  beforeEach(() => {
    listeners.updated = [];
    vi.clearAllMocks();
  });

  it('after End, the snapshot re-read keeps the ended revision and its final report', async () => {
    api.standupCurrent.mockResolvedValue(standup('armed', REPORT));
    const { result } = renderHook(() => useStandupLive(true, false));
    await waitFor(() => expect(result.current.input.standup?.status).toBe('armed'));
    await waitFor(() => expect(listeners.updated.length).toBe(1));
    const readsBefore = api.standupCurrent.mock.calls.length;

    const ended = standup('ended', REPORT);
    api.standupEnd.mockResolvedValueOnce(ended);
    // `standup_current` answers the last ended revision once nothing is live.
    // A distinct object, so the test can tell the re-read from the End answer it replaces.
    const reread = { ...ended };
    api.standupCurrent.mockResolvedValue(reread);
    await act(async () => { await result.current.actions.end(); });
    expect(result.current.input.standup).toBe(ended);
    act(() => { for (const l of listeners.updated) l(); });

    await waitFor(() => expect(api.standupCurrent.mock.calls.length).toBeGreaterThan(readsBefore));
    await waitFor(() => expect(result.current.input.standup).toBe(reread));
    expect(lifeOf(result.current.input.standup)).toBe('ended');
    expect(result.current.input.standup?.report).toEqual(REPORT);
  });
});
