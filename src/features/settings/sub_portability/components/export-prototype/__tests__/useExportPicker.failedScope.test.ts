import { describe, it, expect, vi, beforeEach } from 'vitest';
import { renderHook, act, waitFor } from '@testing-library/react';

// A failed scope read must never be published as an empty, settled list: the
// modal would paint "no results" and the export would ship without that
// scope, silently. And on a reopen the rows that are shown and the ids that
// are exported must come from the same state.

const alpha = { id: 'p1', name: 'Alpha', enabled: true, starred: false, description: null, model_profile: null };
const beta = { id: 'p2', name: 'Beta', enabled: true, starred: false, description: null, model_profile: null };

const listPersonas = vi.fn(async () => [alpha, beta]);

vi.mock('@/api/agents/personas', () => ({ listPersonas: () => listPersonas() }));
vi.mock('@/api/vault/credentials', () => ({ listCredentials: vi.fn(async () => []) }));
vi.mock('@/api/pipeline/teams', () => ({
  listTeams: vi.fn(async () => []),
  listTeamMembers: vi.fn(async () => []),
}));
vi.mock('@/api/devTools/kpis', () => ({ listAllKpis: vi.fn(async () => []) }));
vi.mock('@/api/devTools/devTools', () => ({ listProjects: vi.fn(async () => []) }));
vi.mock('@/api/devTools/workspaces', () => ({ listWorkspaces: vi.fn(async () => []) }));
vi.mock('@/api/twin/twin', () => ({ listProfiles: vi.fn(async () => []) }));
vi.mock('@/api/system/dataPortability', async (orig) => ({
  ...(await orig<Record<string, unknown>>()),
  getExportStats: vi.fn(async () => ({ athenaCoreCount: 0, athenaLearnedCount: 0 })),
}));

import { useExportPicker } from '../useExportPicker';

beforeEach(() => {
  vi.clearAllMocks();
  listPersonas.mockImplementation(async () => [alpha, beta]);
});

describe('useExportPicker - a failed scope read', () => {
  it('reports the scope as failed on a cold open, not as an empty settled list', async () => {
    listPersonas.mockRejectedValueOnce(new Error('ipc down'));
    const hook = renderHook(() => useExportPicker(true, vi.fn()));
    await waitFor(() => expect(hook.result.current.inv.loading).toBe(false));

    expect(hook.result.current.inv.failed.personas).toBe(true);
    expect(hook.result.current.inv.failedScopes).toEqual(['personas']);
    // Every other scope landed.
    expect(hook.result.current.inv.failed.teams).toBe(false);
  });

  it('retry re-reads the scope and clears the failure', async () => {
    listPersonas.mockRejectedValueOnce(new Error('ipc down'));
    const hook = renderHook(() => useExportPicker(true, vi.fn()));
    await waitFor(() => expect(hook.result.current.inv.failed.personas).toBe(true));

    act(() => hook.result.current.retry('personas'));
    await waitFor(() => expect(hook.result.current.inv.failed.personas).toBe(false));
    expect(hook.result.current.inv.personas.map((p) => p.id)).toEqual(['p1', 'p2']);
    expect(hook.result.current.counts.personas.selected).toBe(2);
    expect(hook.result.current.inv.failedScopes).toEqual([]);
  });

  it('a failed reopen keeps the rows it showed, so the shown list and the exported ids agree', async () => {
    const onExport = vi.fn();
    const hook = renderHook(({ open }) => useExportPicker(open, onExport), { initialProps: { open: true } });
    await waitFor(() => expect(hook.result.current.inv.loading).toBe(false));
    expect(hook.result.current.inv.personas).toHaveLength(2);

    hook.rerender({ open: false });
    listPersonas.mockRejectedValueOnce(new Error('ipc down'));
    hook.rerender({ open: true });
    await waitFor(() => expect(hook.result.current.inv.failed.personas).toBe(true));

    const shown = hook.result.current.inv.personas.map((p) => p.id).sort();
    act(() => hook.result.current.commit());
    const exported = [...onExport.mock.calls[0]![0].personaIds].sort();

    expect(shown).toEqual(['p1', 'p2']);
    // Every exported id is a row the user can see (and untick).
    for (const id of exported) expect(shown).toContain(id);
    expect(hook.result.current.inv.failedScopes).toEqual(['personas']);
  });

  it('a read superseded by closing the modal does not write into the next session', async () => {
    let resolveLate!: (v: (typeof alpha)[]) => void;
    listPersonas.mockImplementationOnce(() => new Promise((r) => { resolveLate = r; }));
    const hook = renderHook(({ open }) => useExportPicker(open, vi.fn()), { initialProps: { open: true } });
    hook.rerender({ open: false });
    hook.rerender({ open: true });
    await waitFor(() => expect(hook.result.current.inv.pending.personas).toBe(false));
    expect(hook.result.current.inv.personas).toHaveLength(2);

    await act(async () => {
      resolveLate([alpha]);
      await Promise.resolve();
    });
    expect(hook.result.current.inv.personas).toHaveLength(2);
  });
});
