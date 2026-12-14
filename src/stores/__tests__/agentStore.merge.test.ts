import { describe, it, expect, beforeEach } from 'vitest';
import { useAgentStore } from '../agentStore';
import { _resetDedupCacheForTests } from '../util/dedupedStorage';

/**
 * Tests for the `persona-ui-agents` persist `merge`.
 *
 * Source: src/stores/agentStore.ts — only `selectedPersonaId` is persisted.
 * The retired persona chat used to persist `activeChatSessionId` and
 * `chatMode` too, so every blob an older build wrote still carries them; it
 * must hydrate, and those keys must not come back as state.
 *
 * Strategy: seed localStorage with the persisted shape we want to test, call
 * `useAgentStore.persist.rehydrate()`, then read the merged state. This
 * exercises the real `merge` callback rather than a copy of its logic.
 */

const STORAGE_KEY = 'persona-ui-agents';

function seedPersistedAgentStore(state: Record<string, unknown>) {
  localStorage.setItem(STORAGE_KEY, JSON.stringify({ state, version: 0 }));
}

describe('agentStore persist merge', () => {
  beforeEach(() => {
    localStorage.clear();
    _resetDedupCacheForTests();
    useAgentStore.setState({ selectedPersonaId: null });
  });

  it('hydrates a blob an older build wrote with the retired chat keys', async () => {
    seedPersistedAgentStore({
      chatMode: 'ops',
      selectedPersonaId: 'p-42',
      activeChatSessionId: 'sess-1',
    });
    await useAgentStore.persist.rehydrate();
    const state = useAgentStore.getState() as unknown as Record<string, unknown>;
    expect(state.selectedPersonaId).toBe('p-42');
    expect('activeChatSessionId' in state).toBe(false);
    expect('chatMode' in state).toBe(false);
  });

  it('writes only the selected persona back', async () => {
    useAgentStore.setState({ selectedPersonaId: 'p-9' });
    await vi_waitForWrite();
    const raw = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? '{}') as { state?: Record<string, unknown> };
    expect(raw.state).toEqual({ selectedPersonaId: 'p-9' });
  });

  it('ignores a selectedPersonaId of the wrong type', async () => {
    useAgentStore.setState({ selectedPersonaId: 'p-1' });
    seedPersistedAgentStore({ selectedPersonaId: 42 });
    await useAgentStore.persist.rehydrate();
    expect(useAgentStore.getState().selectedPersonaId).toBe('p-1');
  });

  it('ignores extra keys in a persisted blob instead of rehydrating them as truth', async () => {
    useAgentStore.setState({ isLoading: false, personas: [] });
    seedPersistedAgentStore({
      selectedPersonaId: 'p-7',
      // An older full-store blob (or a quota-truncated one) carrying transient
      // fields. These must not widen the live slice.
      isLoading: true,
      personas: [{ id: 'ghost' }],
    });
    await useAgentStore.persist.rehydrate();
    const state = useAgentStore.getState();
    expect(state.selectedPersonaId).toBe('p-7');
    expect(state.isLoading).toBe(false);
    expect(state.personas).toEqual([]);
  });
});

/** The deduped storage may defer its write by a tick. */
async function vi_waitForWrite() {
  for (let i = 0; i < 20 && !localStorage.getItem(STORAGE_KEY); i++) {
    await new Promise((r) => setTimeout(r, 10));
  }
}
