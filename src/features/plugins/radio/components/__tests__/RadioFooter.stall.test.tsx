/**
 * RadioFooter: a source that stalls AFTER it played does not stay "buffering"
 * forever. The start-up watchdog is cancelled once playback begins; a later
 * network drop fires `waiting` / `stalled` (often with no `error`), and nothing
 * re-armed a deadline, so the footer kept a Pause button over silence.
 */
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render } from '@testing-library/react';

import { preloadSectionsAsync } from '@/i18n/useTranslation';
import { useToastStore } from '@/stores/toastStore';
import type { RadioState } from '@/lib/bindings/RadioState';
import type { NowPlaying } from '@/lib/bindings/NowPlaying';
import type { Station } from '@/lib/bindings/Station';

const api = vi.hoisted(() => ({
  radioNext: vi.fn().mockResolvedValue({}),
  radioPause: vi.fn().mockResolvedValue({}),
  radioPlay: vi.fn().mockResolvedValue({}),
  radioPrev: vi.fn().mockResolvedValue({}),
  radioReportStatus: vi.fn().mockResolvedValue({}),
  radioSetStation: vi.fn().mockResolvedValue({}),
  radioSetVolume: vi.fn().mockResolvedValue({}),
  radioTrackEnded: vi.fn().mockResolvedValue({}),
  radioFetchSomafmMetadata: vi.fn().mockResolvedValue(null),
}));
vi.mock('@/api/radio', () => api);

const radio = vi.hoisted(() => ({
  snap: {
    state: null as RadioState | null,
    nowPlaying: null as NowPlaying | null,
    stations: [] as Station[],
    loaded: true,
  },
}));
vi.mock('../../hooks/useRadioState', () => ({ useRadioState: () => radio.snap }));
const yt = vi.hoisted(() => ({
  callbacks: {} as { onReady?: () => void; onStateChange?: (code: number) => void },
  handle: { current: null as null | Record<string, ReturnType<typeof vi.fn>> },
}));
vi.mock('../../hooks/useYouTubePlayer', () => ({
  useYouTubePlayer: (_host: unknown, callbacks: typeof yt.callbacks) => {
    yt.callbacks = callbacks;
    return yt.handle;
  },
}));
vi.mock('../../hooks/useMediaSession', () => ({ useMediaSession: () => undefined }));

const store = vi.hoisted(() => ({
  state: {
    radioAutoResume: false,
    radioEnabled: true,
    disabledStationIds: [] as string[],
    collapsedSourceKinds: [] as string[],
    setSourceKindCollapsed: () => undefined,
    setStationDisabled: () => undefined,
    setRadioEnabled: () => undefined,
  },
}));
vi.mock('@/stores/systemStore', () => ({
  useSystemStore: (selector: (s: typeof store.state) => unknown) => selector(store.state),
}));

const STREAM: Station = {
  id: 'groovesalad',
  slug: 'groovesalad',
  name: 'Groove Salad',
  description: 'Ambient beats',
  accentColor: '#7c3aed',
  sourceUrl: null,
  sourceLabel: 'SomaFM',
  source: { kind: 'stream', streamUrl: 'https://example.invalid/groovesalad.mp3' },
};
const OTHER_STREAM: Station = {
  ...STREAM,
  id: 'dronezone',
  slug: 'dronezone',
  name: 'Drone Zone',
  source: { kind: 'stream', streamUrl: 'https://example.invalid/dronezone.mp3' },
};
const MIX: Station = {
  id: 'mix',
  slug: 'mix',
  name: 'Mix',
  description: 'A mix',
  accentColor: '#e11d48',
  sourceUrl: null,
  sourceLabel: 'YouTube',
  source: {
    kind: 'youtubeTracks',
    tracks: [{ videoId: 'dQw4w9WgXcQ', title: 'One', artist: 'A', durationSec: null }],
  },
} as Station;

/** Past the mid-stream stall deadline (30 s) with margin. */
const PAST_DEADLINE_MS = 31_000;
const YT_PLAYING = 1;
const YT_BUFFERING = 3;

function onStream(station: Station, status: RadioState['status']) {
  radio.snap = {
    state: { currentStationId: station.id, status, volume: 0.5, stationCursors: {} },
    nowPlaying: { station, track: null, trackIndexInStation: null, status },
    stations: [STREAM, OTHER_STREAM],
    loaded: true,
  };
}

function onMix() {
  radio.snap = {
    state: {
      currentStationId: 'mix',
      status: 'playing',
      volume: 0.4,
      stationCursors: { mix: { currentTrackIndex: 0, positionSec: 0, shuffleOrder: [0] } },
    } as RadioState,
    nowPlaying: {
      station: MIX,
      track: (MIX.source as { tracks: NowPlaying['track'][] }).tracks[0]!,
      trackIndexInStation: 0,
      status: 'playing',
    },
    stations: [MIX],
    loaded: true,
  };
}

function reported(status: string): number {
  return api.radioReportStatus.mock.calls.filter((c) => c[0] === status).length;
}

function errorToasts(): number {
  return useToastStore.getState().toasts.filter((x) => x.kind === 'standard' && x.type === 'error').length;
}

async function mount() {
  const { default: RadioFooter } = await import('../RadioFooter');
  let utils!: ReturnType<typeof render>;
  await act(async () => {
    utils = render(<RadioFooter />);
  });
  const audio = utils.container.querySelector('audio');
  if (!audio) throw new Error('audio element not rendered');
  return { ...utils, audio, RadioFooter };
}

describe('RadioFooter mid-stream stall', () => {
  beforeAll(async () => {
    await preloadSectionsAsync('en', ['radio']);
    Object.defineProperty(HTMLMediaElement.prototype, 'play', {
      configurable: true,
      value: () => Promise.resolve(),
    });
    Object.defineProperty(HTMLMediaElement.prototype, 'pause', { configurable: true, value: () => undefined });
    Object.defineProperty(HTMLMediaElement.prototype, 'load', { configurable: true, value: () => undefined });
  });

  beforeEach(async () => {
    for (const fn of Object.values(api)) fn.mockClear();
    yt.callbacks = {};
    yt.handle.current = null;
    useToastStore.setState({ toasts: [] });
    // Not a launch: this session already drove the radio.
    const launchMod = await import('../../hooks/radioLaunch');
    launchMod.markRadioDriven();
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('a stream that stalls after playing is stopped once, with one toast', async () => {
    onStream(STREAM, 'playing');
    const { audio } = await mount();
    act(() => { fireEvent.playing(audio); });
    act(() => { fireEvent.stalled(audio); });
    expect(reported('buffering')).toBe(1);

    act(() => { vi.advanceTimersByTime(PAST_DEADLINE_MS); });
    expect(reported('stopped')).toBe(1);
    expect(errorToasts()).toBe(1);

    // A further `waiting` after the stop arms nothing new.
    act(() => { fireEvent.waiting(audio); });
    act(() => { vi.advanceTimersByTime(PAST_DEADLINE_MS); });
    expect(reported('stopped')).toBe(1);
    expect(errorToasts()).toBe(1);
  });

  it('a rebuffer that recovers inside the deadline stops nothing', async () => {
    onStream(STREAM, 'playing');
    const { audio } = await mount();
    act(() => { fireEvent.playing(audio); });
    act(() => { fireEvent.waiting(audio); });
    act(() => { vi.advanceTimersByTime(10_000); });
    act(() => { fireEvent.playing(audio); });
    act(() => { vi.advanceTimersByTime(PAST_DEADLINE_MS); });
    expect(reported('stopped')).toBe(0);
    expect(errorToasts()).toBe(0);
  });

  it('a slow rebuffer longer than the start-up watchdog is not killed', async () => {
    onStream(STREAM, 'playing');
    const { audio } = await mount();
    act(() => { fireEvent.playing(audio); });
    act(() => { fireEvent.waiting(audio); });
    act(() => { vi.advanceTimersByTime(12_000); });
    expect(reported('stopped')).toBe(0);
    expect(errorToasts()).toBe(0);
  });

  it('the deadline is cleared by a pause', async () => {
    onStream(STREAM, 'playing');
    const { audio, rerender, RadioFooter } = await mount();
    act(() => { fireEvent.playing(audio); });
    act(() => { fireEvent.stalled(audio); });
    // The user pressed Pause: the backend state comes back paused. jsdom's
    // stubbed audio never leaves `paused`, so drive the element as playing.
    Object.defineProperty(audio, 'paused', { configurable: true, value: false });
    onStream(STREAM, 'paused');
    act(() => { rerender(<RadioFooter />); });
    act(() => { vi.advanceTimersByTime(PAST_DEADLINE_MS); });
    expect(reported('stopped')).toBe(0);
    expect(errorToasts()).toBe(0);
  });

  it('the deadline is cleared by a station change (no toast for a station left)', async () => {
    onStream(STREAM, 'playing');
    const { audio, rerender, RadioFooter } = await mount();
    act(() => { fireEvent.playing(audio); });
    act(() => { fireEvent.stalled(audio); });
    onStream(OTHER_STREAM, 'stopped');
    act(() => { rerender(<RadioFooter />); });
    act(() => { vi.advanceTimersByTime(PAST_DEADLINE_MS); });
    expect(reported('stopped')).toBe(0);
    expect(errorToasts()).toBe(0);
  });

  it('the deadline is cleared on unmount', async () => {
    onStream(STREAM, 'playing');
    const { audio, unmount } = await mount();
    act(() => { fireEvent.playing(audio); });
    act(() => { fireEvent.stalled(audio); });
    unmount();
    act(() => { vi.advanceTimersByTime(PAST_DEADLINE_MS); });
    expect(errorToasts()).toBe(0);
  });

  it('a YouTube BUFFERING that never resolves is stopped once, with one toast', async () => {
    onMix();
    await mount();
    act(() => { yt.callbacks.onStateChange?.(YT_PLAYING); });
    act(() => { yt.callbacks.onStateChange?.(YT_BUFFERING); });
    expect(reported('buffering')).toBe(1);
    act(() => { vi.advanceTimersByTime(PAST_DEADLINE_MS); });
    expect(reported('stopped')).toBe(1);
    expect(errorToasts()).toBe(1);
  });

  it('a YouTube BUFFERING that resolves inside the deadline stops nothing', async () => {
    onMix();
    await mount();
    act(() => { yt.callbacks.onStateChange?.(YT_PLAYING); });
    act(() => { yt.callbacks.onStateChange?.(YT_BUFFERING); });
    act(() => { vi.advanceTimersByTime(5_000); });
    act(() => { yt.callbacks.onStateChange?.(YT_PLAYING); });
    act(() => { vi.advanceTimersByTime(PAST_DEADLINE_MS); });
    expect(reported('stopped')).toBe(0);
    expect(errorToasts()).toBe(0);
  });
});
