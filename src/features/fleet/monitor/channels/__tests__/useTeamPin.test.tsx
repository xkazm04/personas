import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, renderHook } from '@testing-library/react';
import type { TeamChannelItem } from '@/lib/bindings/TeamChannelItem';

/**
 * Pin is a control the operator pressed. Its failure went to `silentCatch`, so
 * a refused pin looked exactly like a pin that had not been pressed yet.
 */

const createTeamMemory = vi.fn();
vi.mock('@/api/pipeline/teamMemories', () => ({
  createTeamMemory: (...a: unknown[]) => createTeamMemory(...a),
}));

const toasted = vi.fn();
const silenced = vi.fn();
vi.mock('@/lib/silentCatch', () => ({
  toastCatch: (context: string) => (e: unknown) => toasted(context, e),
  silentCatch: (context: string) => (e: unknown) => silenced(context, e),
}));

const t = new Proxy(
  {},
  { get: (_o, section) => new Proxy({}, { get: (_s, key) => `${String(section)}.${String(key)}` }) },
);
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({ t, tx: (s: unknown) => String(s) }),
}));

const addToast = vi.fn();
vi.mock('@/stores/toastStore', () => ({
  useToastStore: (selector: (s: { addToast: typeof addToast }) => unknown) => selector({ addToast }),
}));

const ROW = { id: 'row-1', body: 'Remember this', label: 'message', personaId: null } as unknown as TeamChannelItem;

beforeEach(() => {
  createTeamMemory.mockReset();
  toasted.mockReset();
  silenced.mockReset();
  addToast.mockReset();
});

describe('useTeamPin', () => {
  it('raises a toast when the pin fails, and marks nothing pinned', async () => {
    const err = { error: 'database is locked', kind: 'Internal' };
    createTeamMemory.mockRejectedValue(err);
    const { useTeamPin } = await import('../useTeamPin');
    const { result } = renderHook(() => useTeamPin('team-1'));
    await act(async () => {
      result.current.pin(ROW);
    });
    expect(toasted).toHaveBeenCalledWith('conversation:pin', err);
    expect(silenced).not.toHaveBeenCalled();
    expect(result.current.pinned.has('row-1')).toBe(false);
  });

  it('a successful pin behaves as before: marked pinned, success toast', async () => {
    createTeamMemory.mockResolvedValue({ id: 'm-1' });
    const { useTeamPin } = await import('../useTeamPin');
    const { result } = renderHook(() => useTeamPin('team-1'));
    await act(async () => {
      result.current.pin(ROW);
    });
    expect(result.current.pinned.has('row-1')).toBe(true);
    expect(addToast).toHaveBeenCalledWith('monitor.conv_pinned', 'success');
    expect(toasted).not.toHaveBeenCalled();
  });
});
