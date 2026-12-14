import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Loader2, Pause, Play, Radio, SkipBack, SkipForward, Volume1, Volume2, VolumeX } from 'lucide-react';
import { useTranslation } from '@/i18n/useTranslation';
import { silentCatch } from '@/lib/silentCatch';
import { useSystemStore } from '@/stores/systemStore';
import { useToastStore } from '@/stores/toastStore';
import type { PlayStatus } from '@/lib/bindings/PlayStatus';
import { useMediaSession } from '../hooks/useMediaSession';
import { claimRadioLaunchDecision } from '../hooks/radioLaunch';
import { useRadioState } from '../hooks/useRadioState';
import { somafmSlugForStation, useSomafmMetadata } from '../hooks/useSomafmMetadata';
import { useYouTubePlayer } from '../hooks/useYouTubePlayer';
import {
  radioNext,
  radioPause,
  radioPlay,
  radioPrev,
  radioReportStatus,
  radioSetStation,
  radioSetVolume,
  radioTrackEnded,
} from '@/api/radio';
import NowPlayingCard from './NowPlayingCard';
import StationPicker from './StationPicker';
import TitleCrossfade from './TitleCrossfade';
import VolumePopover from './VolumePopover';

import Button from '@/features/shared/components/buttons/Button';

import { Tooltip } from '@/features/shared/components/display/Tooltip';
import { PressSurface } from '@/features/shared/components/buttons';
/**
 * Time we give either engine to reach `playing` state after a play/load.
 * Past this, treat the source as unavailable: surface a toast and (for
 * YouTube) advance the cursor so a single bad video doesn't deadlock
 * the station.
 */
const PLAYBACK_WATCHDOG_MS = 8000;
/**
 * Once a source HAS played, how long a rebuffer (`waiting` / `stalled`, or a
 * YouTube BUFFERING) may last before the source is treated as dead: toast once,
 * report `stopped`. Without it a mid-stream network drop left the footer on
 * "buffering" with a Pause button over silence, forever. Deliberately well
 * above PLAYBACK_WATCHDOG_MS so a slow link's ordinary rebuffer is not killed.
 * Not yet measured against a throttled stream.
 */
const MIDSTREAM_STALL_MS = 30000;

/** Poll interval for YouTube `getCurrentTime` — drives the progress bar. */
const PROGRESS_POLL_MS = 1000;
/** Persist position to backend every Nth progress tick. */
const POSITION_REPORT_EVERY_N_TICKS = 5;
/** How long the crossfade runs on either side of a natural track-end. */
const CROSSFADE_DURATION_MS = 1500;
/** Trigger the fade-out when the current track has this many seconds left. */
const CROSSFADE_TRIGGER_BEFORE_END_SEC = 1.6;

function formatTime(sec: number): string {
  const m = Math.floor(sec / 60);
  const s = Math.max(0, Math.floor(sec % 60));
  return `${m}:${s.toString().padStart(2, '0')}`;
}

/** YT IFrame Player state codes. */
const YT_STATE = {
  UNSTARTED: -1,
  ENDED: 0,
  PLAYING: 1,
  PAUSED: 2,
  BUFFERING: 3,
  CUED: 5,
} as const;

/** YT errors we treat as "skip this track and keep the radio rolling". */
function isFatalYouTubeError(code: number): boolean {
  // 100 video not found, 101/150 embedding disabled by uploader,
  // 5 HTML5 player error (often hostile responses), 2 invalid video id.
  return code === 2 || code === 5 || code === 100 || code === 101 || code === 150;
}

/**
 * YouTube video IDs are exactly 11 chars from `[A-Za-z0-9_-]`. Anything
 * outside that shape is guaranteed-broken (typoed paste, accidentally a
 * full URL, empty, etc.) — the IFrame Player would still eventually
 * fire `onError 2`, but we'd burn ~1-2s waiting for that round-trip.
 * Validate up front so we can skip instantly.
 */
const YT_VIDEO_ID_RE = /^[A-Za-z0-9_-]{11}$/;
function isValidYouTubeVideoId(videoId: string): boolean {
  return YT_VIDEO_ID_RE.test(videoId);
}

/**
 * Radio controller. Renders inside `DesktopFooter` as a centered child.
 * Owns two playback engines:
 *
 * - **YouTube IFrame Player** for `youtubeTracks` stations — mounted in
 *   a hidden 200×200 div positioned off-screen so the audio plays
 *   without the video being visible.
 * - **HTML5 `<audio>`** for `stream` stations — mounted in the footer
 *   itself (no visible UI, just an audio element).
 *
 * Backend `RadioState` is the source of truth; effects translate that
 * into imperative engine calls. Engine events are reported back via
 * `radio_report_status` to keep persisted state in sync.
 */
export default function RadioFooter() {
  const { t, tx } = useTranslation();
  const { state, nowPlaying, stations, loaded } = useRadioState();
  const autoResume = useSystemStore((s) => s.radioAutoResume);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [volumeOpen, setVolumeOpen] = useState(false);
  const [detailsOpen, setDetailsOpen] = useState(false);

  const audioRef = useRef<HTMLAudioElement | null>(null);
  /** Trigger wrappers: a popover treats a press inside its anchor as its own. */
  const volumeAnchorRef = useRef<HTMLDivElement | null>(null);
  const detailsAnchorRef = useRef<HTMLDivElement | null>(null);
  const pickerAnchorRef = useRef<HTMLDivElement | null>(null);
  const ytHostRef = useRef<HTMLDivElement | null>(null);
  const watchdogRef = useRef<number | null>(null);
  const lastReportedRef = useRef<PlayStatus>('stopped');
  const currentStreamUrlRef = useRef<string | null>(null);
  const currentVideoIdRef = useRef<string | null>(null);
  /**
   * Last non-zero volume the user picked. Mute restores from here so
   * toggling unmute returns to where the user was — not the default 0.7.
   */
  const lastNonZeroVolumeRef = useRef<number>(0.7);
  /** Current/total seconds for the YouTube progress bar; null when N/A. */
  const [progress, setProgress] = useState<{ currentSec: number; durationSec: number } | null>(null);
  /**
   * Crossfade plumbing. `crossfadingRef` flips on for the duration of an
   * animated volume change so the volume-sync useEffect doesn't slap the
   * player back to `state.volume` mid-fade. `fadeRafRef` holds the in-
   * flight rAF id; `fadedOutVideoIdRef` remembers which track we've
   * already started the end-of-track fade for so the trigger fires once
   * per track rather than every progress poll.
   */
  const crossfadingRef = useRef<boolean>(false);
  const fadeRafRef = useRef<number | null>(null);
  const fadedOutVideoIdRef = useRef<string | null>(null);
  /**
   * Session blacklist of YouTube video IDs that have failed this run —
   * either via a fatal onError (100/101/150/etc.) or via the silent-stall
   * watchdog. The engine-sync useEffect checks this set before issuing
   * `player.loadVideo` and short-circuits to `radioTrackEnded` if the
   * incoming id is already known-broken, sparing the user another
   * "unavailable" toast on every shuffle wrap.
   *
   * `skipBudgetRef` caps consecutive blacklist-skips so an entirely
   * broken station can't loop forever — it resets on station change
   * and on every successful PLAYING state.
   */
  const failedVideoIdsRef = useRef<Set<string>>(new Set());
  const skipBudgetRef = useRef<number>(0);
  const stationTrackCountRef = useRef<number>(0);

  const stationKind = nowPlaying?.station.source.kind ?? null;
  const isStream = stationKind === 'stream';
  const isYoutube = stationKind === 'youtubeTracks';

  const somafmSlug = somafmSlugForStation(
    stationKind,
    nowPlaying?.station.sourceLabel ?? null,
    nowPlaying?.station.slug ?? null,
  );
  const streamMetadata = useSomafmMetadata(somafmSlug);

  const reportStatus = useCallback((status: PlayStatus, positionSec: number | null = null) => {
    if (lastReportedRef.current === status && positionSec === null) return;
    lastReportedRef.current = status;
    radioReportStatus(status, positionSec).catch(silentCatch('radio:report-status'));
  }, []);

  const cancelWatchdog = useCallback(() => {
    if (watchdogRef.current !== null) {
      window.clearTimeout(watchdogRef.current);
      watchdogRef.current = null;
    }
  }, []);

  const showUnavailableToast = useCallback(
    (label: string) => {
      useToastStore
        .getState()
        .addToast(tx(t.radio.unavailable_toast, { station: label }), 'error');
    },
    [t, tx],
  );

  const armWatchdog = useCallback(
    (label: string, onTimeout: () => void) => {
      cancelWatchdog();
      watchdogRef.current = window.setTimeout(() => {
        watchdogRef.current = null;
        if (lastReportedRef.current === 'playing') return;
        showUnavailableToast(label);
        onTimeout();
      }, PLAYBACK_WATCHDOG_MS);
    },
    [cancelWatchdog, showUnavailableToast],
  );

  /** The station on air now, read by the stall deadline when it fires. */
  const stationIdRef = useRef<string | null>(null);
  useEffect(() => {
    stationIdRef.current = nowPlaying?.station.id ?? null;
  }, [nowPlaying?.station.id]);

  /**
   * Arm the mid-stream stall deadline. Only a rebuffer AFTER the source played
   * arms it (start-up is the playback watchdog's job), and it shares
   * `watchdogRef`, so every existing cancel site - playing again, pause/stop,
   * station or track change, unmount - clears it. When it fires it acts only
   * if the same station is still on air and still buffering.
   */
  const armStallWatchdog = useCallback(
    (onTimeout: () => void) => {
      if (lastReportedRef.current !== 'playing' || !nowPlaying) return;
      const stationId = nowPlaying.station.id;
      const label = nowPlaying.station.name;
      cancelWatchdog();
      watchdogRef.current = window.setTimeout(() => {
        watchdogRef.current = null;
        if (lastReportedRef.current !== 'buffering') return;
        if (stationIdRef.current !== stationId) return;
        showUnavailableToast(label);
        onTimeout();
      }, MIDSTREAM_STALL_MS);
    },
    [cancelWatchdog, showUnavailableToast, nowPlaying],
  );

  const onYtStateChange = useCallback(
    (code: number) => {
      if (code === YT_STATE.PLAYING) {
        cancelWatchdog();
        reportStatus('playing');
        // Successful play replenishes the skip budget — a later run of
        // bad tracks can be skipped again without giving up early.
        skipBudgetRef.current = stationTrackCountRef.current;
      } else if (code === YT_STATE.PAUSED) {
        if (lastReportedRef.current !== 'stopped') reportStatus('paused');
      } else if (code === YT_STATE.BUFFERING) {
        // On the deadline, `stopped` round-trips through the backend's
        // radio:state broadcast, and the engine-sync effect pauses the player.
        armStallWatchdog(() => reportStatus('stopped'));
        reportStatus('buffering');
      } else if (code === YT_STATE.ENDED) {
        // Natural end-of-track — let backend advance the cursor.
        radioTrackEnded().catch(silentCatch('radio:track-ended'));
      }
      // CUED / UNSTARTED → no-op
    },
    [cancelWatchdog, reportStatus, armStallWatchdog],
  );

  const onYtError = useCallback(
    (code: number) => {
      cancelWatchdog();
      if (isFatalYouTubeError(code)) {
        // Remember this videoId as broken for the rest of the session
        // so the next shuffle wrap doesn't put us through the same toast.
        const failedId = currentVideoIdRef.current;
        if (failedId) failedVideoIdsRef.current.add(failedId);
        // Skip past the unplayable track. Toast only if the next track
        // also fails — the watchdog covers that.
        radioTrackEnded().catch(silentCatch('radio:track-ended'));
      } else {
        reportStatus('stopped');
        if (nowPlaying) showUnavailableToast(nowPlaying.station.name);
      }
    },
    [cancelWatchdog, reportStatus, showUnavailableToast, nowPlaying],
  );

  /**
   * The IFrame player accepts commands only after its `onReady`. The engine
   * sync below must re-run then: the radio state usually arrives first (the
   * IFrame API loads from the network), and without this a station that is
   * already `playing` at that moment (resume on launch) stayed silent with no
   * watchdog armed until some unrelated state change.
   */
  const [ytReady, setYtReady] = useState(false);
  const ytHandle = useYouTubePlayer(ytHostRef, {
    onReady: () => setYtReady(true),
    onStateChange: onYtStateChange,
    onError: onYtError,
  });

  // ---------------------------------------------------------------------
  // Engine sync — translate backend RadioState into imperative engine calls.
  // ---------------------------------------------------------------------

  // Stream engine.
  useEffect(() => {
    const audio = audioRef.current;
    if (!audio) return;
    const desiredPlaying = state?.status === 'playing' || state?.status === 'buffering';

    if (!isStream) {
      // Switched away from a stream station — pause the audio element.
      if (!audio.paused) audio.pause();
      currentStreamUrlRef.current = null;
      return;
    }

    const desiredUrl =
      nowPlaying?.station.source.kind === 'stream' ? nowPlaying.station.source.streamUrl : null;
    if (!desiredUrl) return;

    if (currentStreamUrlRef.current !== desiredUrl) {
      currentStreamUrlRef.current = desiredUrl;
      audio.src = desiredUrl;
      audio.load();
      cancelWatchdog();
      lastReportedRef.current = 'stopped';
      if (desiredPlaying) {
        audio.play().catch(silentCatch('radio:audio-play'));
        armWatchdog(nowPlaying!.station.name, () => {
          audio.pause();
          reportStatus('stopped');
        });
      }
      return;
    }

    if (desiredPlaying && audio.paused) {
      audio.play().catch(silentCatch('radio:audio-play'));
      armWatchdog(nowPlaying!.station.name, () => {
        audio.pause();
        reportStatus('stopped');
      });
    } else if (!desiredPlaying && !audio.paused) {
      audio.pause();
      cancelWatchdog();
    }
  }, [isStream, nowPlaying, state?.status, armWatchdog, cancelWatchdog, reportStatus]);

  // YouTube engine.
  useEffect(() => {
    const player = ytReady ? ytHandle.current : null;
    if (!player || !isYoutube || !nowPlaying) {
      // Switched away from YT — pause the player so audio stops.
      // The handle's `pause()` swallows errors internally for the
      // not-yet-ready case.
      if (!isYoutube && ytHandle.current) {
        ytHandle.current.pause();
        currentVideoIdRef.current = null;
      }
      return;
    }
    const videoId = nowPlaying.track?.videoId ?? null;
    const desiredPlaying = state?.status === 'playing' || state?.status === 'buffering';
    if (!videoId) return;

    if (currentVideoIdRef.current !== videoId) {
      currentVideoIdRef.current = videoId;
      cancelWatchdog();
      lastReportedRef.current = 'stopped';

      // Fast path: malformed videoId (typoed paste, accidentally a full
      // URL, etc.) — skip without round-tripping through the IFrame
      // Player's onError. The backend's `next` will reshuffle on wrap,
      // and the (rare) all-tracks-broken case still terminates because
      // each skip advances the cursor.
      if (!isValidYouTubeVideoId(videoId)) {
        radioTrackEnded().catch(silentCatch('radio:track-ended-malformed'));
        return;
      }

      // Session blacklist: silently skip known-broken videos until the
      // budget runs out. The budget caps at the station's track count
      // so an entirely-broken station can't infinitely loop — once we
      // exhaust the budget, the next bad track plays normally and the
      // existing toast/watchdog path surfaces the failure.
      if (failedVideoIdsRef.current.has(videoId) && skipBudgetRef.current > 0) {
        skipBudgetRef.current -= 1;
        radioTrackEnded().catch(silentCatch('radio:track-ended-blacklisted'));
        return;
      }

      const startSeconds =
        (state?.currentStationId &&
          state.stationCursors?.[state.currentStationId]?.positionSec) || 0;
      player.loadVideo(videoId, { startSeconds, autoplay: desiredPlaying });
      if (desiredPlaying) {
        armWatchdog(nowPlaying.station.name, () => {
          // Most "embed disabled" tracks would have fired onError already;
          // this watchdog handles the silent-stall variant by blacklisting
          // the videoId + skipping. Without the blacklist add, the next
          // wrap of the shuffle would silently stall on the same track.
          const stalledId = currentVideoIdRef.current;
          if (stalledId) failedVideoIdsRef.current.add(stalledId);
          radioTrackEnded().catch(silentCatch('radio:track-ended'));
        });
      }
      return;
    }

    if (desiredPlaying) {
      player.play();
    } else {
      player.pause();
      cancelWatchdog();
    }
  }, [isYoutube, nowPlaying, state?.status, state?.stationCursors, state?.currentStationId, ytHandle, ytReady, armWatchdog, cancelWatchdog]);

  // Volume sync (both engines). Skip the YT player path during a
  // crossfade animation so the rAF loop owns volume exclusively until
  // the fade lands on its target.
  useEffect(() => {
    if (!state) return;
    if (audioRef.current && Math.abs(audioRef.current.volume - state.volume) > 0.01) {
      audioRef.current.volume = state.volume;
    }
    if (!crossfadingRef.current && ytReady) {
      ytHandle.current?.setVolume(state.volume);
    }
  }, [state?.volume, state, ytHandle, ytReady]);

  // Animate the YouTube player volume between two values over a duration.
  // Used by the end-of-track fade-out and start-of-next fade-in, so the
  // shuffled tracklist sounds continuous instead of hard-cutting between
  // every song. Eased in-out so the transition feels natural to the ear.
  const animateYtVolume = useCallback(
    (from: number, to: number, durationMs: number) => {
      const player = ytHandle.current;
      if (!player) return;
      if (fadeRafRef.current !== null) {
        window.cancelAnimationFrame(fadeRafRef.current);
      }
      crossfadingRef.current = true;
      const start = performance.now();
      const step = (now: number) => {
        const linearT = Math.min(1, (now - start) / durationMs);
        const eased = linearT < 0.5
          ? 2 * linearT * linearT
          : 1 - Math.pow(-2 * linearT + 2, 2) / 2;
        const v = from + (to - from) * eased;
        player.setVolume(v);
        if (linearT < 1) {
          fadeRafRef.current = window.requestAnimationFrame(step);
        } else {
          fadeRafRef.current = null;
          crossfadingRef.current = false;
        }
      };
      fadeRafRef.current = window.requestAnimationFrame(step);
    },
    [ytHandle],
  );

  // Trigger the end-of-track fade-out as currentSec nears durationSec.
  // We use a `fadedOutVideoIdRef` so this runs at most once per track:
  // every subsequent progress poll inside the trigger window is a no-op.
  useEffect(() => {
    if (!isYoutube) return;
    if (!progress || progress.durationSec <= 0) return;
    if (state?.status !== 'playing') return;
    const videoId = nowPlaying?.track?.videoId ?? null;
    if (!videoId || fadedOutVideoIdRef.current === videoId) return;
    const remaining = progress.durationSec - progress.currentSec;
    if (remaining > 0 && remaining <= CROSSFADE_TRIGGER_BEFORE_END_SEC) {
      fadedOutVideoIdRef.current = videoId;
      animateYtVolume(state?.volume ?? 0.7, 0, CROSSFADE_DURATION_MS);
    }
  }, [isYoutube, progress, state?.status, state?.volume, nowPlaying?.track?.videoId, animateYtVolume]);

  // Fade the new track in from 0 once it loads, but only if the prior
  // track was actually faded out (so the user's first play of the day
  // doesn't start from silence).
  useEffect(() => {
    if (!isYoutube) return;
    const videoId = nowPlaying?.track?.videoId ?? null;
    if (!videoId) return;
    if (fadedOutVideoIdRef.current && fadedOutVideoIdRef.current !== videoId) {
      animateYtVolume(0, state?.volume ?? 0.7, CROSSFADE_DURATION_MS);
      fadedOutVideoIdRef.current = null;
    }
  }, [isYoutube, nowPlaying?.track?.videoId, state?.volume, animateYtVolume]);

  // Cancel any in-flight crossfade on unmount.
  useEffect(
    () => () => {
      if (fadeRafRef.current !== null) {
        window.cancelAnimationFrame(fadeRafRef.current);
        fadeRafRef.current = null;
      }
      crossfadingRef.current = false;
    },
    [],
  );

  useEffect(() => () => cancelWatchdog(), [cancelWatchdog]);

  // The launch decision, once per app launch (see radioLaunch.ts), after the
  // persisted state has loaded. The backend keeps `status` as it was when the
  // app quit, so a session that quit mid-song arrives here `playing`:
  // - setting on: resume the persisted station if it is not already live;
  // - setting off: a persisted `playing` is silenced, never auto-started.
  useEffect(() => {
    if (!loaded || !state) return;
    if (!claimRadioLaunchDecision()) return;
    const live = state.status === 'playing' || state.status === 'buffering';
    if (autoResume) {
      if (state.currentStationId && !live) radioPlay().catch(silentCatch('radio:auto-resume'));
    } else if (live) {
      radioPause().catch(silentCatch('radio:launch-quiet'));
    }
  }, [loaded, autoResume, state]);

  // Reset progress bar whenever the current track or station changes.
  useEffect(() => {
    setProgress(null);
  }, [nowPlaying?.track?.videoId, nowPlaying?.station.id]);

  // Track count + skip budget reset on station change. The budget caps
  // consecutive blacklist-skips; resetting here lets a new station's
  // bad tracks be skipped fully even if the previous station exhausted
  // its budget.
  useEffect(() => {
    const tracks =
      nowPlaying?.station.source.kind === 'youtubeTracks'
        ? nowPlaying.station.source.tracks
        : null;
    stationTrackCountRef.current = tracks?.length ?? 0;
    skipBudgetRef.current = stationTrackCountRef.current;
  }, [nowPlaying?.station.id, nowPlaying?.station.source]);

  // Poll the YouTube player for current time + duration while playing.
  // Every Nth tick also reports the position to the backend so the
  // station cursor resumes mid-track across restarts.
  useEffect(() => {
    if (!isYoutube || state?.status !== 'playing') return;
    let tick = 0;
    const id = window.setInterval(() => {
      const player = ytHandle.current;
      if (!player) return;
      const currentSec = player.getCurrentTime();
      const durationSec = player.getDuration();
      if (durationSec > 0) {
        setProgress({
          currentSec: Math.round(currentSec),
          durationSec: Math.round(durationSec),
        });
      }
      tick += 1;
      if (tick % POSITION_REPORT_EVERY_N_TICKS === 0) {
        reportStatus('playing', Math.round(currentSec));
      }
    }, PROGRESS_POLL_MS);
    return () => window.clearInterval(id);
  }, [isYoutube, state?.status, ytHandle, reportStatus]);

  // ---------------------------------------------------------------------
  // Render.
  // ---------------------------------------------------------------------

  const status = state?.status ?? 'stopped';
  const isPlayingNow = status === 'playing' || status === 'buffering';
  const isBuffering = status === 'buffering';
  const accent = nowPlaying?.station.accentColor ?? '#666';

  const togglePlay = () => {
    (isPlayingNow ? radioPause() : radioPlay()).catch(silentCatch('radio:footer'));
  };
  const onPrev = () => {
    if (!isYoutube) return;
    radioPrev().catch(silentCatch('radio:footer'));
  };
  const onNext = () => {
    if (!isYoutube) return;
    radioNext().catch(silentCatch('radio:footer'));
  };
  const pickStation = (id: string) => {
    setPickerOpen(false);
    radioSetStation(id).catch(silentCatch('radio:footer'));
  };

  const currentVolume = state?.volume ?? 0.7;
  const muted = currentVolume <= 0.001;
  // Keep the restore-target fresh whenever the user holds the slider above 0.
  if (currentVolume > 0.001) lastNonZeroVolumeRef.current = currentVolume;

  const onVolumeChange = (v: number) => {
    radioSetVolume(v).catch(silentCatch('radio:set-volume'));
  };
  const onMuteToggle = () => {
    const next = muted ? lastNonZeroVolumeRef.current || 0.7 : 0;
    radioSetVolume(next).catch(silentCatch('radio:mute'));
  };
  const VolumeIcon = muted ? VolumeX : currentVolume < 0.5 ? Volume1 : Volume2;

  const onAudioPlaying = () => {
    cancelWatchdog();
    reportStatus('playing');
  };
  const onAudioPause = () => {
    if (lastReportedRef.current === 'stopped') return;
    reportStatus('paused');
  };
  const onAudioWaiting = () => {
    armStallWatchdog(() => {
      audioRef.current?.pause();
      reportStatus('stopped');
    });
    reportStatus('buffering');
  };
  const onAudioError = () => {
    cancelWatchdog();
    reportStatus('stopped');
    if (nowPlaying) showUnavailableToast(nowPlaying.station.name);
  };

  const titleLine = useMemo(() => {
    if (!nowPlaying) return t.radio.idle_title;
    if (nowPlaying.track) return `${nowPlaying.track.artist} — ${nowPlaying.track.title}`;
    if (streamMetadata) return `${streamMetadata.artist} — ${streamMetadata.title}`;
    return nowPlaying.station.name;
  }, [nowPlaying, streamMetadata, t]);

  // The OS transport (headset buttons, media keys, the now-playing overlay)
  // drives the same commands as the footer buttons. Prev/next stay unavailable
  // for live streams, exactly as the footer disables them.
  useMediaSession({
    active: Boolean(nowPlaying) && status !== 'stopped',
    playing: isPlayingNow,
    title: nowPlaying?.track?.title ?? streamMetadata?.title ?? nowPlaying?.station.name ?? '',
    artist: nowPlaying?.track?.artist ?? streamMetadata?.artist ?? nowPlaying?.station.sourceLabel ?? '',
    album: nowPlaying?.station.name,
    onPlay: () => { radioPlay().catch(silentCatch('radio:media-session')); },
    onPause: () => { radioPause().catch(silentCatch('radio:media-session')); },
    onNext: isYoutube ? onNext : null,
    onPrevious: isYoutube ? onPrev : null,
  });

  // Off-screen host for the YouTube player. 200×200 stays above YT's
  // minimum playable size; positioning takes it off the visible canvas.
  const ytHostStyle: React.CSSProperties = {
    position: 'fixed',
    left: '-10000px',
    top: '-10000px',
    width: '200px',
    height: '200px',
    pointerEvents: 'none',
  };

  if (!loaded || stations.length === 0) {
    return null;
  }

  return (
    <div
      role="region"
      aria-label={t.radio.footer_label}
      className="flex items-center gap-1 select-none"
    >
      {/* Hidden engines */}
      <audio
        ref={audioRef}
        preload="none"
        onPlaying={onAudioPlaying}
        onPause={onAudioPause}
        onWaiting={onAudioWaiting}
        onStalled={onAudioWaiting}
        onError={onAudioError}
        aria-hidden
      />
      <div ref={ytHostRef} style={ytHostStyle} aria-hidden tabIndex={-1} />

      {/* Visible controls */}
      <Button
        type="button"
        onClick={onPrev}
        disabled={!isYoutube}
        aria-label={t.radio.prev_track}
        tooltip={isYoutube ? t.radio.prev_track : t.radio.prev_track_disabled}
        variant="ghost"
        size="icon-sm"
      >
        <SkipBack className="w-3.5 h-3.5" />
      </Button>
      <Button
        type="button"
        onClick={togglePlay}
        aria-label={isPlayingNow ? t.radio.pause : t.radio.play}
        tooltip={isBuffering ? t.radio.buffering : isPlayingNow ? t.radio.pause : t.radio.play}
        variant="ghost"
        size="icon-sm"
      >
        {isBuffering ? (
          <Loader2 className="w-4 h-4 animate-spin" style={{ color: accent }} />
        ) : isPlayingNow ? (
          <Pause className="w-4 h-4" />
        ) : (
          <Play className="w-4 h-4" />
        )}
      </Button>
      <Button
        type="button"
        onClick={onNext}
        disabled={!isYoutube}
        aria-label={t.radio.next_track}
        tooltip={isYoutube ? t.radio.next_track : t.radio.next_track_disabled}
        variant="ghost"
        size="icon-sm"
      >
        <SkipForward className="w-3.5 h-3.5" />
      </Button>

      <div ref={volumeAnchorRef} className="relative">
        <Button
          type="button"
          onClick={() => setVolumeOpen((v) => !v)}
          aria-label={t.radio.volume_button}
          tooltip={t.radio.volume_button}
          aria-expanded={volumeOpen}
          variant="ghost"
          size="icon-sm"
        >
          <VolumeIcon className="w-3.5 h-3.5" />
        </Button>
        {volumeOpen && (
          <VolumePopover
            volume={currentVolume}
            accentColor={accent}
            onChange={onVolumeChange}
            onMuteToggle={onMuteToggle}
            onClose={() => setVolumeOpen(false)}
            anchorRef={volumeAnchorRef}
          />
        )}
      </div>

      <div ref={detailsAnchorRef} className="relative flex items-center gap-1.5 max-w-[260px] min-w-0 ml-1">
        <Tooltip content={t.radio.expand_button}>
          <button
            type="button"
            onClick={() => setDetailsOpen((v) => !v)}
            className={`w-1.5 h-1.5 rounded-full shrink-0 cursor-pointer hover:scale-150 transition-transform ${
              isBuffering ? 'animate-pulse' : ''
            }`}
            style={{
              background: accent,
              boxShadow: status === 'playing' ? `0 0 6px ${accent}` : 'none',
            }}
            aria-label={t.radio.expand_button} />
        </Tooltip>
        <Tooltip content={t.radio.expand_button}>
          <PressSurface onPress={() => setDetailsOpen((v) => !v)} aria-label={t.radio.expand_button} aria-expanded={detailsOpen} className="relative typo-caption text-ink-2 hover:text-foreground min-w-0 flex-1">
            <TitleCrossfade text={titleLine} />
          </PressSurface>
        </Tooltip>
        {isYoutube && progress && progress.durationSec > 0 && (
          <Tooltip content={tx(t.radio.progress_label, {
              current: formatTime(progress.currentSec),
              total: formatTime(progress.durationSec),
            })}>
            <div
              aria-hidden
              className="absolute -bottom-1 left-0 right-0 h-0.5 rounded-full bg-foreground/10 overflow-hidden"
            >
              <div
                className="h-full transition-[width] duration-1000 ease-linear"
                style={{
                  width: `${Math.min(100, (progress.currentSec / progress.durationSec) * 100)}%`,
                  background: accent,
                }}
              />
            </div>
          </Tooltip>
        )}
        {detailsOpen && nowPlaying && (
          <NowPlayingCard
            nowPlaying={nowPlaying}
            status={status}
            isYoutube={isYoutube}
            progress={progress}
            currentTrackIndex={nowPlaying.trackIndexInStation ?? null}
            streamMetadata={streamMetadata}
            onTogglePlay={togglePlay}
            onPrev={onPrev}
            onNext={onNext}
            onClose={() => setDetailsOpen(false)}
            anchorRef={detailsAnchorRef}
          />
        )}
      </div>

      <div ref={pickerAnchorRef} className="relative">
        <Button
          type="button"
          onClick={() => setPickerOpen((v) => !v)}
          aria-label={t.radio.switch_station}
          tooltip={t.radio.switch_station}
          aria-expanded={pickerOpen}
          variant="ghost"
          size="icon-sm"
          className="ml-1"
        >
          <Radio className="w-3.5 h-3.5" />
        </Button>
        {pickerOpen && (
          <StationPicker
            stations={stations}
            currentStationId={state?.currentStationId ?? null}
            onPick={pickStation}
            onClose={() => setPickerOpen(false)}
            anchorRef={pickerAnchorRef}
          />
        )}
      </div>
    </div>
  );
}
