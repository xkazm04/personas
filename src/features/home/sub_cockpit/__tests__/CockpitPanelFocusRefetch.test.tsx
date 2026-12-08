import { describe, it, expect, beforeEach, vi } from 'vitest';
import { act, render, screen, cleanup, waitFor } from '@testing-library/react';
import { useEffect } from 'react';

import { useAgentStore } from '@/stores/agentStore';
import { useOverviewStore } from '@/stores/overviewStore';
import { useSystemStore } from '@/stores/systemStore';
import CockpitPanel from '../CockpitPanel';

/**
 * The Cockpit refetches Athena's spec on every window focus. On a never-composed profile the
 * answer is `null` forever, so "first read in flight" and "answered: none" look the same unless
 * the source remembers it has answered. It did not: each alt-tab swapped the starter grid (or the
 * empty hero) for the ghost and remounted it when the IPC answered.
 */
const cockpitSpy = vi.fn();
const gridMounts = { count: 0 };

vi.mock('@/api/companion', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/api/companion')>()),
  companionGetCockpit: () => cockpitSpy(),
}));

vi.mock('@/api/overview/observability', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/api/overview/observability')>()),
  getMetricsSummary: () => new Promise(() => {}),
}));

vi.mock('../panel/CockpitGrid', async (importOriginal) => {
  const mod = await importOriginal<typeof import('../panel/CockpitGrid')>();
  function CountingGrid(props: Parameters<typeof mod.CockpitGrid>[0]) {
    useEffect(() => {
      gridMounts.count += 1;
    }, []);
    return <mod.CockpitGrid {...props} />;
  }
  return { ...mod, CockpitGrid: CountingGrid };
});

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function seedRoster(personas: unknown[]) {
  useAgentStore.setState({
    personas: personas as never,
    executions: [],
    isLoading: false,
    fetchPersonas: (async () => {}) as never,
  });
}

describe('CockpitPanel - a focus refetch runs under the shown body', () => {
  beforeEach(() => {
    cleanup();
    localStorage.clear();
    cockpitSpy.mockReset();
    gridMounts.count = 0;
    useSystemStore.setState({
      contextualCockpit: null,
      onboardingCompleted: true,
      onboardingDismissedAtStep: null,
    });
    useOverviewStore.setState({ homeRunsSample: null });
  });

  it('keeps the starter grid mounted while a focus refetch is pending', async () => {
    seedRoster([{ id: 'p1', name: 'Triage Bot', enabled: true }]);
    cockpitSpy.mockResolvedValueOnce(null);
    render(<CockpitPanel />);

    const grid = await screen.findByTestId('cockpit-grid');
    expect(gridMounts.count).toBe(1);

    for (let i = 0; i < 3; i++) {
      const pending = deferred<null>();
      cockpitSpy.mockReturnValueOnce(pending.promise);
      act(() => {
        window.dispatchEvent(new Event('focus'));
      });
      // The second read is in flight: the same grid node is still there.
      expect(screen.getByTestId('cockpit-grid')).toBe(grid);
      await act(async () => {
        pending.resolve(null);
        await pending.promise;
      });
      expect(screen.getByTestId('cockpit-grid')).toBe(grid);
    }
    expect(cockpitSpy).toHaveBeenCalledTimes(4);
    expect(gridMounts.count).toBe(1);
  });

  it('still shows the ghost on first paint, before the first read settles', async () => {
    seedRoster([{ id: 'p1', name: 'Triage Bot', enabled: true }]);
    const first = deferred<null>();
    cockpitSpy.mockReturnValueOnce(first.promise);
    render(<CockpitPanel />);
    expect(screen.queryByTestId('cockpit-grid')).toBeNull();
    await act(async () => {
      first.resolve(null);
      await first.promise;
    });
    expect(screen.getByTestId('cockpit-grid')).toBeInTheDocument();
  });

  it('a spec that arrives on a focus refetch replaces the starter', async () => {
    seedRoster([{ id: 'p1', name: 'Triage Bot', enabled: true }]);
    cockpitSpy.mockResolvedValueOnce(null);
    render(<CockpitPanel />);
    await screen.findByTestId('cockpit-grid');

    cockpitSpy.mockResolvedValueOnce({
      specJson: JSON.stringify({ title: 'Composed by Athena', widgets: [] }),
    });
    await act(async () => {
      window.dispatchEvent(new Event('focus'));
    });
    await waitFor(() => {
      expect(screen.getByLabelText('Composed by Athena')).toBeInTheDocument();
    });
  });

  it('a focus refetch that rejects leaves the shown body in place', async () => {
    seedRoster([{ id: 'p1', name: 'Triage Bot', enabled: true }]);
    cockpitSpy.mockResolvedValueOnce(null);
    render(<CockpitPanel />);
    const grid = await screen.findByTestId('cockpit-grid');

    cockpitSpy.mockRejectedValueOnce(new Error('ipc down'));
    await act(async () => {
      window.dispatchEvent(new Event('focus'));
    });
    expect(screen.getByTestId('cockpit-grid')).toBe(grid);
    expect(gridMounts.count).toBe(1);
  });

  it('the empty hero does not blink on focus', async () => {
    seedRoster([]);
    cockpitSpy.mockResolvedValueOnce(null);
    render(<CockpitPanel />);
    const hero = await screen.findByTestId('cockpit-empty-state');

    const pending = deferred<null>();
    cockpitSpy.mockReturnValueOnce(pending.promise);
    act(() => {
      window.dispatchEvent(new Event('focus'));
    });
    expect(screen.getByTestId('cockpit-empty-state')).toBe(hero);
    await act(async () => {
      pending.resolve(null);
      await pending.promise;
    });
    expect(screen.getByTestId('cockpit-empty-state')).toBe(hero);
  });
});
