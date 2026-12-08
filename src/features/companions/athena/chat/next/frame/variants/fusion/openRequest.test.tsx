// An explicit "open this thread" request raises Fusion's conversation sheet.
//
// Fusion keeps "is the conversation sheet up" in its own state; Standup's
// "Talk it through" / "Plan with Athena" and app-initiated prompts only called
// `setState('open')`, so the seeded thread stayed behind the resting capsule.
// The frame's collaborators are stubbed: this pins the frame's own mode logic.
import { act, cleanup, render, screen } from '@testing-library/react';
import type { ReactNode } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { AthenaChatEngine } from '../../../../athenaChatEngine';

vi.mock('../../../useWorkforce', () => ({
  useWorkforce: () => ({ items: [], counts: { live: 0, waiting: 0 } }),
}));
vi.mock('../../../useProcessColumns', () => ({ useProcessColumns: () => [] }));
vi.mock('../../../useLayerRefOpener', () => ({ useLayerRefOpener: () => () => undefined }));
vi.mock('./useManaged', () => ({ useManaged: () => [] }));
vi.mock('./useCapsuleRead', () => ({ useCapsuleRead: () => ({}) }));
vi.mock('./useIslandKeys', () => ({ useIslandKeys: () => undefined }));
vi.mock('./SendFlight', () => ({
  useSendFlight: () => ({ flight: null, launch: () => undefined, land: () => undefined }),
  SendFlight: () => null,
}));
vi.mock('./Island', () => ({
  useLayerSize: () => ({ w: 1000, h: 800 }),
  Island: ({ mode, rest, open }: { mode: string; rest: ReactNode; open: ReactNode }) => (
    <div>{mode === 'rest' ? rest : open}</div>
  ),
}));
vi.mock('./IslandCapsule', () => ({ IslandCapsule: () => <button type="button">capsule</button> }));
vi.mock('./Conversation', () => ({ Conversation: () => null }));
vi.mock('./Composer', () => ({ Composer: () => <textarea data-testid="companion-input" /> }));
vi.mock('./Rail', () => ({ Rail: () => null }));
vi.mock('./DecisionStage', () => ({ DecisionStage: () => null }));
vi.mock('../../../useLayer', async () => {
  const { useState } = await import('react');
  return {
    useLayer: () => {
      const [view, setView] = useState<{ kind: string; focus?: string | null }>({ kind: 'chat' });
      return {
        view,
        back: () => setView({ kind: 'chat' }),
        openWork: (focus: string | null = null) => setView({ kind: 'work', focus }),
      };
    },
  };
});

import { useAthenaStore } from '../../../../../athenaStore';
import { FusionFrame } from './index';

const engine = { messages: [], send: vi.fn() } as unknown as AthenaChatEngine;

const mode = () => screen.getByTestId('companion-panel').getAttribute('data-island-mode');

beforeEach(() => {
  useAthenaStore.setState({ chatSheetRequested: false, state: 'open' });
});
afterEach(cleanup);

describe('FusionFrame open-thread requests', () => {
  it('mounting with no request rests on the capsule', () => {
    render(<FusionFrame engine={engine} lifted={false} />);
    expect(mode()).toBe('rest');
  });

  it('a request while resting raises the conversation sheet and focuses the composer', () => {
    render(<FusionFrame engine={engine} lifted={false} />);
    expect(mode()).toBe('rest');

    act(() => useAthenaStore.getState().openConversation('thread-1'));

    expect(mode()).toBe('chat');
    expect(useAthenaStore.getState().activeConversationId).toBe('thread-1');
    expect(useAthenaStore.getState().chatSheetRequested).toBe(false);
    expect(document.activeElement).toBe(screen.getByTestId('companion-input'));
  });

  it('a request that mounts the frame opens it on the conversation', () => {
    act(() => useAthenaStore.getState().openConversation());
    render(<FusionFrame engine={engine} lifted={false} />);
    expect(mode()).toBe('chat');
  });

  it('a plain panel open (orb tap) still rests', () => {
    render(<FusionFrame engine={engine} lifted={false} />);
    act(() => useAthenaStore.getState().setState('open'));
    expect(mode()).toBe('rest');
  });

  it('closing the panel drops a request nobody consumed', () => {
    useAthenaStore.setState({ chatSheetRequested: true });
    act(() => useAthenaStore.getState().setState('collapsed'));
    expect(useAthenaStore.getState().chatSheetRequested).toBe(false);
  });
});
