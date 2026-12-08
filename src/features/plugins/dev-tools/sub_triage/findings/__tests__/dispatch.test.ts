// @vitest-environment node
import { describe, it, expect, vi } from 'vitest';

const getIdea = vi.fn();
const reportSystemOpOutcome = vi.fn();
const addToast = vi.fn();
const listProjects = vi.fn();
const createTask = vi.fn();
const acceptIdea = vi.fn();
const linkFleetTask = vi.fn();
const spawnSession = vi.fn();
vi.mock('@/api/devTools/devTools', () => ({
  getIdea: (...a: unknown[]) => getIdea(...a),
  listProjects: (...a: unknown[]) => listProjects(...a),
  createTask: (...a: unknown[]) => createTask(...a),
  executeTask: vi.fn(),
  acceptIdea: (...a: unknown[]) => acceptIdea(...a),
  linkFleetTask: (...a: unknown[]) => linkFleetTask(...a),
}));
vi.mock('@/api/fleet/fleet', () => ({ spawnSession: (...a: unknown[]) => spawnSession(...a) }));
vi.mock('@/api/systemOps', () => ({
  reportSystemOpOutcome: (...a: unknown[]) => reportSystemOpOutcome(...a),
}));
vi.mock('@/stores/toastStore', () => ({ useToastStore: { getState: () => ({ addToast }) } }));
vi.mock('@/stores/systemStore', () => ({ useSystemStore: { getState: () => ({ activeProjectId: null }) } }));

import { dispatchFinding, dispatchPrompt, handleSignalDispatchRequested } from '../dispatch';
import type { DevIdea } from '@/lib/bindings/DevIdea';

function idea(over: Partial<DevIdea>): DevIdea {
  return {
    id: 'i1',
    project_id: 'p1',
    title: 'Route summarize-email to a cheaper model',
    description: 'Investigate the call site; route to Haiku if quality holds.',
    evidence: JSON.stringify({ costUsd: 120, thresholdUsd: 5 }),
    ...over,
  } as unknown as DevIdea;
}

describe('dispatchPrompt', () => {
  it('carries the evidence, so the agent can tell whether it actually fixed the thing', () => {
    const p = dispatchPrompt(idea({}));
    expect(p).toContain('Route summarize-email to a cheaper model');
    expect(p).toContain('route to Haiku');
    expect(p).toContain('costUsd');
    // The bar is the number moving — not a plausible-looking diff.
    expect(p).toMatch(/move them, not merely look plausible/i);
  });

  it('degrades cleanly when a finding has no evidence', () => {
    const p = dispatchPrompt(idea({ evidence: null }));
    expect(p).toContain('Route summarize-email');
    expect(p).not.toContain('Evidence this was raised on');
    expect(p).not.toMatch(/null|undefined/);
  });

  it('survives a bare finding (title only)', () => {
    const p = dispatchPrompt(idea({ description: null, evidence: null }));
    expect(p.trim()).toBe('Route summarize-email to a cheaper model');
  });
});

describe('handleSignalDispatchRequested - a failed dispatch', () => {
  it('reports the IPC error text to the automation row, not "[object Object]"', async () => {
    // invokeWithTimeout rejects with a serialized AppError object, never an Error.
    getIdea.mockRejectedValue({ error: 'Idea i9 not found', kind: 'NotFound' });
    reportSystemOpOutcome.mockResolvedValue(true);

    await handleSignalDispatchRequested('i9', 'runner', 'auto-1');

    await vi.waitFor(() => expect(reportSystemOpOutcome).toHaveBeenCalled());
    expect(reportSystemOpOutcome).toHaveBeenCalledWith('auto-1', 'failed', 'Idea i9 not found');
    expect(addToast).toHaveBeenCalledWith(expect.stringContaining('failed'), 'error');
  });
});

describe('dispatchFinding - the Fleet (hand-steered) arm', () => {
  function fleetReady() {
    vi.clearAllMocks();
    getIdea.mockResolvedValue(idea({ status: 'pending' }));
    listProjects.mockResolvedValue([{ id: 'p1', root_path: 'C:/repo' }]);
    acceptIdea.mockResolvedValue({});
  }

  it('binds the task row to the session it opened, so a Start batch cannot pick it up', async () => {
    fleetReady();
    spawnSession.mockResolvedValue('sess-42');
    linkFleetTask.mockResolvedValue({ id: 't1', session_id: 'sess-42', status: 'running' });

    const out = await dispatchFinding('i1', 'fleet');

    expect(linkFleetTask).toHaveBeenCalledWith(
      'sess-42',
      'Route summarize-email to a cheaper model',
      'p1',
      expect.stringContaining('route to Haiku'),
      'i1',
    );
    // No unbound queued row is created beside the bound one.
    expect(createTask).not.toHaveBeenCalled();
    expect(out).toBe('opened a Fleet session (task linked)');
  });

  it('a failed spawn leaves no task row behind', async () => {
    fleetReady();
    spawnSession.mockRejectedValue({ error: 'claude not on PATH', kind: 'ProcessSpawn' });

    await expect(dispatchFinding('i1', 'fleet')).rejects.toBeTruthy();
    expect(linkFleetTask).not.toHaveBeenCalled();
    expect(createTask).not.toHaveBeenCalled();
  });

  it('accepts a pending finding through the verdict door, not a raw status write', async () => {
    fleetReady();
    spawnSession.mockResolvedValue('sess-1');
    linkFleetTask.mockResolvedValue({ id: 't1' });

    await dispatchFinding('i1', 'fleet');

    expect(acceptIdea).toHaveBeenCalledWith('i1', 'pending');
  });

  it('says so when the session opened but the task could not be linked', async () => {
    fleetReady();
    spawnSession.mockResolvedValue('sess-1');
    linkFleetTask.mockRejectedValue({ error: 'db locked', kind: 'Database' });

    expect(await dispatchFinding('i1', 'fleet')).toBe('opened a Fleet session (task not linked)');
  });
});
