// @vitest-environment node
import { describe, it, expect, vi } from 'vitest';

const persona = { id: 'persona-1', design_context: 'start' };
const state = {
  personas: [persona],
  selectedPersona: persona as typeof persona | null,
  applyPersonaOp: vi.fn(async (_id: string, op: { design_context: string }) => {
    state.personas[0] = { ...state.personas[0], design_context: op.design_context };
  }),
};
vi.mock('@/stores/agentStore', () => ({
  useAgentStore: Object.assign(vi.fn(), { getState: () => state }),
}));
// The mutator imports its design_context helpers from this module (the mock used to name
// `sub_lab/use-cases/UseCasesList`, which the mutator no longer imports, so it applied to nothing).
// `applyDesignContextMutation` takes a raw string updater and never calls these three.
vi.mock('@/features/agents/shared/designContext', () => ({
  parseDesignContext: vi.fn(), serializeDesignContext: vi.fn(), mergeCredentialLink: vi.fn(),
}));

import { applyDesignContextMutation } from '../useDesignContextMutator';

describe('applyDesignContextMutation', () => {
  it('reads the latest persona row after selection changes while writes are queued', async () => {
    const first = applyDesignContextMutation('persona-1', (ctx) => `${ctx}:A`);
    const second = applyDesignContextMutation('persona-1', (ctx) => `${ctx}:B`);
    state.selectedPersona = null;

    expect(await first).toEqual({ applied: true });
    expect(await second).toEqual({ applied: true });
    expect(state.personas[0].design_context).toBe('start:A:B');
  });

  it('reports the message of an IPC AppError rejection as the reason', async () => {
    state.selectedPersona = persona;
    state.applyPersonaOp.mockRejectedValueOnce({ error: 'Persona is locked', kind: 'Conflict' });

    expect(await applyDesignContextMutation('persona-1', (ctx) => ctx)).toEqual({ applied: false, reason: 'Persona is locked' });
  });
});
