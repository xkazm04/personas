/**
 * A voice preview stopped while it is still synthesizing never plays.
 *
 * The stop branch only paused `audioRef.current`, which is still null during
 * synthesis, so the awaited synthesize resolved and played the clip with the
 * button already back on "preview".
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, renderHook } from '@testing-library/react';

let resolveSynth: (url: string) => void = () => undefined;
const synthesize = vi.fn(
  () =>
    new Promise<string>((resolve) => {
      resolveSynth = resolve;
    }),
);
const play = vi.fn(() => ({ audio: { pause: vi.fn() } as unknown as HTMLAudioElement, done: new Promise<void>(() => undefined) }));

vi.mock('../../voicePlayback', () => ({
  synthesize: (...a: unknown[]) => synthesize(...(a as [])),
  play: (...a: unknown[]) => play(...(a as [])),
}));
vi.mock('../../useTtsSettings', () => ({ useTtsSettings: () => undefined }));
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({ t: { athena: { voice_test_sentence: 'Hello there.' } } }),
}));

import { useVoicePreview } from '../voiceEngineShared';

const revoke = vi.fn();
// The preview's own promise only settles when playback ends, which these
// fakes never do, so the tests flush the event loop instead of awaiting it.
const flush = () => new Promise<void>((r) => setTimeout(r, 0));

beforeEach(() => {
  synthesize.mockClear();
  play.mockClear();
  revoke.mockClear();
  URL.revokeObjectURL = revoke;
});

describe('useVoicePreview', () => {
  it('a stop during synthesis plays nothing and revokes the clip', async () => {
    const { result } = renderHook(() => useVoicePreview('af_bella', 'kokoro', 'kokoro'));

    act(() => {
      void result.current.onPreview();
    });
    expect(result.current.previewState).toBe('synth');

    await act(async () => {
      await result.current.onPreview(); // the toggle: stop
    });
    expect(result.current.previewState).toBe('idle');

    await act(async () => {
      resolveSynth('blob:late');
      await flush();
    });

    expect(play).not.toHaveBeenCalled();
    expect(revoke).toHaveBeenCalledWith('blob:late');
    expect(result.current.previewState).toBe('idle');
  });

  it('unmounting during synthesis plays nothing', async () => {
    const { result, unmount } = renderHook(() => useVoicePreview('af_bella', 'kokoro', 'kokoro'));

    act(() => {
      void result.current.onPreview();
    });
    unmount();
    resolveSynth('blob:orphan');
    await flush();

    expect(play).not.toHaveBeenCalled();
    expect(revoke).toHaveBeenCalledWith('blob:orphan');
  });

  it('an uninterrupted preview still plays', async () => {
    const { result } = renderHook(() => useVoicePreview('af_bella', 'kokoro', 'kokoro'));

    act(() => {
      void result.current.onPreview();
    });
    await act(async () => {
      resolveSynth('blob:ok');
      await Promise.resolve();
    });
    expect(play).toHaveBeenCalledWith('blob:ok');
    expect(result.current.previewState).toBe('playing');
  });
});
