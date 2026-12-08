import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor, act } from '@testing-library/react';
import type { PersonaPromptVersion } from '@/lib/bindings/PersonaPromptVersion';

const labGetVersions = vi.fn();
const labGetVersionRatings = vi.fn();

vi.mock('@/api/agents/lab', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/api/agents/lab')>()),
  labGetVersions: (...args: unknown[]) => labGetVersions(...args),
  labGetVersionRatings: (...args: unknown[]) => labGetVersionRatings(...args),
}));
vi.mock('@/hooks/personas/usePersonaCapabilities', () => ({
  useSelectedPersonaCapabilities: () => [],
}));
vi.mock('@/features/companions/athena/useSeedAthenaComposer', () => ({
  useSeedAthenaComposer: () => () => {},
}));
vi.mock('../../arena/ArenaPanel', () => ({ ArenaPanel: () => null }));
// The failure line's key is added to en.json by the Director; until then give
// the table a message so its error branch is observable.
vi.mock('@/i18n/useTranslation', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/i18n/useTranslation')>();
  return {
    ...actual,
    useTranslation: () => {
      const real = actual.useTranslation();
      const lab = { ...real.t.agents.lab } as Record<string, string>;
      lab.vr_load_failed = lab.vr_load_failed ?? "Couldn't load this agent's versions.";
      return { ...real, t: { ...real.t, agents: { ...real.t.agents, lab } } };
    },
  };
});

import { useAgentStore } from '@/stores/agentStore';
import { LabVersionsTable } from '../LabVersionsTable';

const version = (id: string, personaId: string, n: number) =>
  ({
    id,
    persona_id: personaId,
    version_number: n,
    tag: 'experimental',
    change_summary: null,
  }) as PersonaPromptVersion;

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('LabVersionsTable persona scope', () => {
  beforeEach(() => {
    labGetVersions.mockReset();
    labGetVersionRatings.mockReset();
    labGetVersionRatings.mockResolvedValue([]);
    useAgentStore.setState({
      selectedPersona: { id: 'persona-b', name: 'Agent B', model_profile: null },
      promptVersions: [version('ver-a1', 'persona-a', 7)],
      versionRatings: [],
      sliceErrors: {},
    } as never);
  });

  it("does not paint the previous agent's versions while this agent's fetch is pending", () => {
    labGetVersions.mockReturnValue(new Promise(() => {}));
    render(<LabVersionsTable />);
    expect(screen.queryByText('v7')).toBeNull();
    expect(screen.getByRole('status')).toBeTruthy();
  });

  it('shows a failure with a working retry instead of the empty state when the fetch fails', async () => {
    labGetVersions.mockRejectedValueOnce(new Error('boom'));
    render(<LabVersionsTable />);
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain("Couldn't load this agent's versions");
    expect(screen.queryByText('v7')).toBeNull();
    expect(screen.queryByText('No versions yet')).toBeNull();

    labGetVersions.mockResolvedValueOnce([version('ver-b1', 'persona-b', 3)]);
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    await waitFor(() => expect(screen.getByText('v3')).toBeTruthy());
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it("a slow reply for the agent the user left does not overwrite the current agent's versions", async () => {
    const forA = deferred<PersonaPromptVersion[]>();
    const forB = deferred<PersonaPromptVersion[]>();
    labGetVersions.mockImplementation((id: string) => (id === 'persona-a' ? forA.promise : forB.promise));
    const { fetchVersions } = useAgentStore.getState();
    const a = fetchVersions('persona-a');
    const b = fetchVersions('persona-b');
    await act(async () => {
      forB.resolve([version('ver-b1', 'persona-b', 3)]);
      await b;
      forA.resolve([version('ver-a1', 'persona-a', 7)]);
      await a;
    });
    expect(useAgentStore.getState().promptVersions.map((v) => v.id)).toEqual(['ver-b1']);
  });
});
