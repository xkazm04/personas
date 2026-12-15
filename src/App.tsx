import { Component, lazy, Profiler, Suspense, useCallback, useEffect, useRef, useState, type ProfilerOnRenderCallback, type ReactNode } from "react";
import { AnimatePresence, LazyMotion, m, MotionConfig } from "framer-motion";

// framer-motion's animation features load after first paint; the startup tree
// renders `m.*` components (see src/lib/motion/motionFeatures.ts).
const loadMotionFeatures = () => import("@/lib/motion/motionFeatures").then((mod) => mod.default);
import { framerReducedMotion } from "@/lib/motion/framerReducedMotion";
import { useThemeStore } from "@/stores/themeStore";
import PersonasPage from "@/features/personas/PersonasPage";
import UpdateBanner from "@/features/shared/chrome/UpdateBanner";
import CliReadinessBanner from "@/features/shared/chrome/CliReadinessBanner";
import { ToastContainer } from "@/features/shared/chrome/ToastContainer";
import { LiveChannelOverlay } from "@/features/fleet/monitor/live/LiveChannelOverlay";
import { GoalBannerHost } from "@/features/notepad/notifications/GoalBannerHost";
import RemoteApprovalPrompt from "@/features/cloud/RemoteApprovalPrompt";
import PairApprovalModal from "@/features/settings/sub_api_keys/components/PairApprovalModal";
import { FirstUseConsentModal, hasUserConsented, storedConsentVersion } from "@/features/shared/components/overlays/FirstUseConsentModal";
import { useAuthStore } from "@/stores/authStore";
import VibeThemeProvider from "@/features/shared/components/layout/VibeThemeProvider";
import { AriaLiveProvider } from "@/features/shared/components/feedback/AriaLiveProvider";
import { ChartGradientDefs } from "@/features/overview/sub_usage/components/ChartGradientDefs";
import { ResourcePickerHost } from "@/features/vault/sub_credentials/components/picker/ResourcePickerHost";
import { toggleMobilePreview } from "@/lib/utils/platform/platform";
import { useMobilePreview } from "@/hooks/utility/interaction/useMobilePreview";
import TitleBar from "@/features/shared/chrome/TitleBar";
import FleetActivityStrip from "@/features/shared/chrome/FleetActivityStrip";
import { useTranslation } from '@/i18n/useTranslation';
import { initPseudoLocale } from '@/i18n/pseudoLocale';
import { useI18nStore } from '@/stores/i18nStore';
import { useSystemStore } from '@/stores/systemStore';
import { useTourStore } from '@/stores/tourStore';
import { useAgentStore } from '@/stores/agentStore';
import { useToastStore } from '@/stores/toastStore';
import { useMotion } from '@/hooks/utility/interaction/useMotion';
import { useDocumentVisibility } from '@/hooks/utility/useDocumentVisibility';
import { createLogger } from "@/lib/log";
import { idlePrefetch } from "@/lib/idlePrefetch";
import { isEcoMode } from "@/lib/ecoMode";
import { useCommandPaletteStore } from "@/stores/commandPaletteStore";
import { AppKeyboardProvider, useAppKeyboard } from "@/lib/keyboard/AppKeyboardProvider";
import ShortcutCheatSheet from "@/lib/keyboard/ShortcutCheatSheet";
import WorkspaceShortcuts from "@/lib/keyboard/WorkspaceShortcuts";
import KeyboardNavMode from "@/lib/keyboard/KeyboardNavMode";
import NavHistoryShortcuts from "@/lib/keyboard/NavHistoryShortcuts";
import { ModalStackProvider } from "@/lib/ui/ModalStackContext";
import { CARD_PADDING, TOOLS_BTN_COMPACT } from "@/lib/utils/designTokens";
import { lazyRetry } from "@/lib/lazyRetry";
import { silentCatch } from "@/lib/silentCatch";
import { BrowserHostVisibility } from "@/features/browser/webview/hostVisibility";
import { setDevlogRouteReader } from "@/lib/devlog";

initPseudoLocale();

// Every devlog record carries the active sidebar section as `route`, read at
// record time (no subscription: the shell's store is the one source).
setDevlogRouteReader(() => useSystemStore.getState().sidebarSection);

const appLogger = createLogger("App");

// Dev-only "click a component → copy its source path" overlay (Ctrl+Shift+L).
// Conditional + lazy so the module and its chunk are absent from prod builds:
// in prod `import.meta.env.DEV` is replaced with `false`, the dynamic import is
// never referenced, and Rollup drops it.
const DevInspector = import.meta.env.DEV
  ? lazy(() =>
      import("@/lib/dev/DevInspector").then((m) => ({ default: m.DevInspector })),
    )
  : null;

// --- Startup freeze attribution (dev only) ----------------------------------
// The freeze watchdog reports `lastAction` when the main thread stalls, but the
// bootstrap only ever marked "appInit:start" — so every startup freeze looked
// identical and told us nothing about which phase blocked. We cache markAction
// once (the watchdog module is already loaded in dev by main.tsx) and call it
// synchronously at each phase boundary, so the next freeze report names the
// real culprit. Dynamic + dev-gated keeps the watchdog tree-shaken from prod.
let _markAction: ((s: string) => void) | null = null;
if (import.meta.env.DEV) {
  void import("./lib/debug/freezeWatchdog").then((m) => { _markAction = m.markAction; });
}
function markPhase(phase: string): void {
  if (!import.meta.env.DEV) return;
  performance.mark(`appInit:${phase}`);
  _markAction?.(`appInit:${phase}`);
}

/**
 * Silent error boundary for invisible components (renders null on error).
 * Logs the failure but doesn't show UI — used for BackgroundServices which
 * normally renders nothing.
 */
class SilentErrorBoundary extends Component<
  { name: string; children: ReactNode },
  { hasError: boolean; retryCount: number }
> {
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private static readonly MAX_RETRIES = 3;
  private static readonly BACKOFF_MS = [5_000, 15_000, 45_000];

  state = { hasError: false, retryCount: 0 };

  static getDerivedStateFromError() { return { hasError: true }; }

  componentDidCatch(error: Error) {
    appLogger.error(`silently failed (attempt ${this.state.retryCount + 1})`, { name: this.props.name, error: error instanceof Error ? error.message : String(error) });

    if (this.state.retryCount < SilentErrorBoundary.MAX_RETRIES) {
      const delay = SilentErrorBoundary.BACKOFF_MS[this.state.retryCount] ?? 45_000;
      this.retryTimer = setTimeout(() => {
        this.setState((prev) => ({ hasError: false, retryCount: prev.retryCount + 1 }));
      }, delay);
    }
  }

  componentWillUnmount() {
    if (this.retryTimer) clearTimeout(this.retryTimer);
  }

  render() { return this.state.hasError ? null : this.props.children; }
}

/**
 * One global overlay, isolated. Each overlay gets its OWN boundary + Suspense,
 * so a single bad chunk (a stale empty dev-server transform, a renamed export,
 * a render bug in one panel) unmounts that one overlay — not the orb, the
 * palette, notifications and the tour together. The group boundary around
 * them stays as the backstop against the whole-app crash (ship-loop item 27).
 * Measured 2026-08-27: NotificationCenter served as an empty module took every
 * overlay in the group down for the session; with islands it takes itself.
 */
function OverlayIsland({ name, children }: { name: string; children: ReactNode }) {
  return (
    <SilentErrorBoundary key={name} name={`overlay:${name}`}>
      <Suspense fallback={null}>{children}</Suspense>
    </SilentErrorBoundary>
  );
}

// Lazy-load overlays and background services — none needed for first paint.
// BackgroundServices hosts hooks that import domain stores (~300 KB deferred).
// lazyRetry instead of raw React.lazy: a failed chunk fetch (dev-server
// restart, post-deploy stale chunk) would otherwise cache the rejection
// forever and brick the overlay until a full page reload.
const BackgroundServices = lazyRetry(() => import("@/features/shared/chrome/BackgroundServices"));
const CommandPalette = lazyRetry(() => import("@/features/shared/chrome/CommandPalette"));
const GuidedTour = lazyRetry(() => import("@/features/onboarding/components/GuidedTour"));
const TourSpotlight = lazyRetry(() => import("@/features/onboarding/components/TourSpotlight"));
const ExecutionMiniPlayer = lazyRetry(() => import("@/features/agents/executionPlayer/ExecutionMiniPlayer"));
const HealingToast = lazyRetry(() => import("@/features/overview/components/feedback/HealingToast").then(m => ({ default: m.HealingToast })));
const SpendAlertWatcher = lazyRetry(() => import("@/features/overview/components/feedback/SpendAlertWatcher").then(m => ({ default: m.SpendAlertWatcher })));
const AlertToastContainer = lazyRetry(() => import("@/features/overview/sub_observability/components/AlertToastContainer").then(m => ({ default: m.AlertToastContainer })));
const DecisionDeckHost = lazyRetry(() => import("@/features/decision-center/deck/DecisionDeckHost"));
const NotificationCenter = lazyRetry(() => import("@/features/shared/chrome/notifications/NotificationCenter").then(m => ({ default: m.NotificationCenter })));
const ShareLinkHandler = lazyRetry(() => import("@/features/settings/sub_network/components/ShareLinkHandler").then(m => ({ default: m.ShareLinkHandler })));
const AthenaChatPanel = lazyRetry(() => import("@/features/companions/athena/chat/AthenaChatPanel"));
const AthenaOrbLayer = lazyRetry(() => import("@/features/companions/athena/orb/AthenaOrbLayer"));
const StudioAttention = lazyRetry(() => import("@/features/studio/StudioAttention"));
// Fleet grid is an app-wide LAYER, not a page surface: the footer raises it
// over whatever you're looking at so checking a CLI never costs a navigation.
// The component itself is cheap (no xterm) — it lazy-loads the terminal grid
// on first open. DEV-only: the grid overlay is dev tooling.
const FleetGridLayer = lazyRetry(() => import("@/features/plugins/fleet/FleetGridLayer"));
// Notepad is an app-wide LAYER on the same pattern, but NOT dev-gated: the
// notepad ships. The component is cheap (open/closed gate + the sweeper
// listener) and lazy-loads the editor host on first open.
const NotepadLayer = lazyRetry(() => import("@/features/notepad/NotepadLayer"));
// Contest notices ("<title> is ready for review") for the live stack. Always
// mounted so a notice lands with the Contest page and the Monitor closed; it
// renders nothing and only listens to `contest-changed`.
const ContestLiveFeeder = lazyRetry(() => import("@/features/plugins/dev-tools/contest/ContestLiveFeeder"));
// Fleet's app-wide bootstrap (session listeners + snapshot + the Rust ticker
// policy push). SEPARATE from FleetGridLayer on purpose and mounted UNGATED —
// see the two mounts below and FleetBootstrap's own header.
const FleetBootstrap = lazyRetry(() => import("@/features/plugins/fleet/FleetBootstrap"));
const AthenaGuideLayer = lazyRetry(() => import("@/features/companions/athena/orb/AthenaGuideLayer"));
// Athena's master switch, as a mount gate. Lazy like everything else in this
// group: it is what decides whether her three overlays exist at all, and none
// of them is needed for first paint.
const AthenaGate = lazyRetry(() => import("@/features/companions/athena/AthenaGate"));
// First-run onboarding overlay. Self-guards on `onboardingActive` (returns null
// until startOnboarding() flips it), so it's safe to mount unconditionally once
// consented. Previously orphaned — built but never rendered (UAT L1
// F-ONBOARDING-DEAD-CODE); the Welcome hero's Get-Started CTA now triggers it.
const OnboardingOverlay = lazyRetry(() => import("@/features/onboarding/components/OnboardingOverlay"));
// One-time modal→tour handoff card. Self-guards on `tourHandoffVisible`, so it's
// safe to mount unconditionally alongside the onboarding overlay.
const TourHandoffOffer = lazyRetry(() => import("@/features/onboarding/components/TourHandoffOffer"));
// Idle-prefetch list: same modules as the lazy() declarations above. Hits the
// V8 module cache so the corresponding lazy() resolves synchronously when the
// overlays mount (or when the user triggers them via Cmd+K, the floating
// monitor, etc.). The transform `.then(m => ({ default: m.X }))` used by some
// lazy() calls is unnecessary here — module identity matches by URL.
const LAZY_OVERLAY_IMPORTS = [
  () => import("@/features/shared/chrome/BackgroundServices"),
  () => import("@/features/shared/chrome/CommandPalette"),
  () => import("@/features/onboarding/components/GuidedTour"),
  () => import("@/features/onboarding/components/TourSpotlight"),
  () => import("@/features/onboarding/components/OnboardingOverlay"),
  () => import("@/features/onboarding/components/TourHandoffOffer"),
  () => import("@/features/agents/executionPlayer/ExecutionMiniPlayer"),
  () => import("@/features/overview/components/feedback/HealingToast"),
  () => import("@/features/overview/components/feedback/SpendAlertWatcher"),
  () => import("@/features/overview/sub_observability/components/AlertToastContainer"),
  () => import("@/features/shared/chrome/notifications/NotificationCenter"),
  () => import("@/features/settings/sub_network/components/ShareLinkHandler"),
  () => import("@/features/companions/athena/chat/AthenaChatPanel"),
  () => import("@/features/companions/athena/orb/AthenaOrbLayer"),
  () => import("@/features/companions/athena/orb/AthenaGuideLayer"),
] as const;

const COMMAND_PALETTE_PRIORITY = 90;

// Keep subscriptions local to this host. These overlays render from stored
// state. Event consumers (Fleet, alert delivery, share links) stay mounted.
function OptionalOverlays() {
  const eco = isEcoMode();
  const tour = useTourStore((s) => !eco || s.tourActive);
  const onboarding = useSystemStore((s) => !eco || s.onboardingActive);
  const handoff = useSystemStore((s) => !eco || s.tourHandoffVisible);
  const player = useAgentStore((s) => !eco || s.miniPlayerPinned);
  return (
    <>
      {tour && <OverlayIsland name="guided-tour"><GuidedTour /></OverlayIsland>}
      {tour && <OverlayIsland name="tour-spotlight"><TourSpotlight /></OverlayIsland>}
      {onboarding && <OverlayIsland name="onboarding"><OnboardingOverlay /></OverlayIsland>}
      {handoff && <OverlayIsland name="tour-handoff"><TourHandoffOffer /></OverlayIsland>}
      {player && <OverlayIsland name="execution-mini-player"><ExecutionMiniPlayer /></OverlayIsland>}
    </>
  );
}

// The shortcut and external open requests work before the palette chunk
// arrives. Closing the Eco palette releases its search indexes and results.
function CommandPaletteHost() {
  const open = useCommandPaletteStore((s) => s.open);
  useAppKeyboard((e) => {
    if (!((e.metaKey || e.ctrlKey) && e.key === 'k')) return false;
    e.preventDefault();
    useCommandPaletteStore.getState().togglePalette('all');
    return true;
  }, { priority: COMMAND_PALETTE_PRIORITY });
  return open || !isEcoMode() ? <CommandPalette /> : null;
}

function DevMobilePreviewShortcut() {
  useAppKeyboard((e) => {
    if (!import.meta.env.DEV || !(e.ctrlKey && e.shiftKey && e.key === 'M')) return false;
    e.preventDefault();
    toggleMobilePreview();
    window.location.reload();
    return true;
  }, { priority: 100 });

  return null;
}

export default function App() {
  const [consented, setConsented] = useState(hasUserConsented);
  const [isVersionBump] = useState(() => {
    const stored = storedConsentVersion();
    return stored !== null && !hasUserConsented();
  });
  // Defer heavy background services until UI is interactive
  const [bgReady, setBgReady] = useState(false);
  useEffect(() => {
    markPhase('start');
    // Dynamic imports: sequence bootstrap phases so cold-start IPC does not
    // contend with first-paint/sidebar data requests.
    void (async () => {
      markPhase('wiring');
      await Promise.all([
        import("@/lib/storeBusWiring").then(m => m.initStoreBus()),
        import("@/lib/eventBridge").then(m => m.initAllListeners()),
      ]);
      markPhase('middleware');
      await import("@/lib/execution/middleware").then(m => m.registerAllMiddleware());
      markPhase('wiring-done');

      // Orphan-draft cleanup: cancels every non-terminal session left over
      // from the previous app run. Deferred behind requestIdleCallback so
      // it never gates first paint — power users with several stale drafts
      // were paying ~500-800ms of additive cancel round-trips on cold start.
      const runBootstrap = () => {
        markPhase('bootstrap-sessions');
        import("@/lib/buildSessionBootstrap")
          .then(m => m.bootstrapActiveBuildSessions())
          .catch(silentCatch("App:bootstrapActiveBuildSessions"));

        // Seed the template catalog into the DB once per session so the
        // onboarding template picker and the gallery are populated on a fresh
        // install WITHOUT first visiting the Templates page. Idempotent
        // (upsert) and deferred behind idle + fire-and-forget, so it never
        // gates first paint. The Templates page hook shares the same runner.
        import("@/lib/personas/templates/seedTemplates")
          .then(m => m.seedCatalogTemplatesOnce())
          .catch(silentCatch("App:seedCatalogTemplatesOnce"));
      };
      const ric = (window as unknown as { requestIdleCallback?: (cb: () => void, opts?: { timeout: number }) => number }).requestIdleCallback;
      if (typeof ric === "function") {
        ric(runBootstrap, { timeout: 1000 });
      } else {
        setTimeout(runBootstrap, 1000);
      }
    })().catch(silentCatch("App:criticalStartupModule"));
    markPhase('auth-init');
    void useAuthStore.getState().initialize();
    // Test automation bridge — exposes window.__TEST__ for MCP-driven testing.
    // Loaded in dev builds always, or in production when PERSONAS_TEST_PORT is set
    // (Rust injects window.__PERSONAS_TEST_MODE__ = true via eval).
    if (import.meta.env.DEV || (window as unknown as Record<string, unknown>).__PERSONAS_TEST_MODE__) {
      // Sequence: bridge first so window.__TEST__ exists, then perfInstrument
      // can register its methods onto it. Both are no-cost no-ops in prod.
      void import("@/test/automation/bridge").then(() => import("@/test/automation/perfInstrument"));
    }

    // Report frontend time-to-interactive to the Rust backend.
    // __BOOT_TIME__ is set in index.html before any JS loads.
    const bootTime = (window as unknown as Record<string, unknown>).__BOOT_TIME__;
    if (typeof bootTime === "number") {
      const tti = performance.now() - bootTime;
      import("@tauri-apps/api/core").then(({ invoke }) => {
        invoke("report_frontend_ready", { ttiMs: tti }).catch(silentCatch("App:reportFrontendReady"));
      });
    }
    // Defer BackgroundServices: health digest, credential remediation, lab events
    // These trigger heavy IPC cascades that compete with UI rendering.
    const bgTimer = setTimeout(() => setBgReady(true), 4000);

    // Warm the V8 module cache for deferred overlay chunks. Drained one chunk
    // per idle slice (see idlePrefetch) and started after a short delay so the
    // burst of chunk evaluations stays out of the contended first-load window
    // where it surfaced as main-thread freezes. By the time the user presses
    // Cmd+K, the lazy() boundary resolves synchronously instead of paying
    // ~80–200 ms of chunk fetch + parse + evaluate on first open.
    const cancelPrefetch = idlePrefetch(LAZY_OVERLAY_IMPORTS, { initialDelayMs: 2000, speculative: true });

    return () => {
      clearTimeout(bgTimer);
      cancelPrefetch();
    };
  }, []);

  const { t } = useTranslation();
  const language = useI18nStore((s) => s.language);
  const fontReady = useI18nStore((s) => s.fontReady);
  const { shouldAnimate } = useMotion();
  const isDocumentVisible = useDocumentVisibility();
  const reduceMotionSetting = useThemeStore((s) => s.reduceMotion);

  useEffect(() => {
    document.documentElement.dataset.documentVisible = String(isDocumentVisible);
    return () => {
      delete document.documentElement.dataset.documentVisible;
    };
  }, [isDocumentVisible]);

  // Toast a localized confirmation when the language changes (skip initial mount).
  const prevLanguageRef = useRef(language);
  useEffect(() => {
    if (prevLanguageRef.current === language) return;
    prevLanguageRef.current = language;
    useToastStore.getState().addToast(t.common.language_changed, 'success', 1600);
  }, [language, t]);

  /* C5 — SHELL SUSPENSION. The monitor / schedules overlays
   * are fully opaque and cover the whole content area, yet the app shell
   * underneath stayed mounted, painted, hit-testable and in the a11y tree.
   * While one of them is open the content wrapper goes `inert` +
   * `content-visibility: hidden`: the browser skips paint/hit-test/a11y for
   * the whole subtree while React state, effects and scroll offsets stay
   * alive (unlike display:none) — reopen is instant, no re-ghost.
   * Dispatch is deliberately NOT in the set: it is a side panel over a
   * translucent scrim, the shell must remain visible beneath it.
   * Suspension is DELAYED past the overlay's entrance animation so the shell
   * never visibly vanishes under a still-fading overlay; restore is
   * immediate on close so the exit fade plays over live content. */
  const headerOverlay = useSystemStore((s) => s.headerOverlay);
  const wantShellSuspend =
    headerOverlay === 'monitor' || headerOverlay === 'schedules';
  const [shellSuspended, setShellSuspended] = useState(false);
  useEffect(() => {
    if (!wantShellSuspend) {
      setShellSuspended(false);
      return;
    }
    const id = setTimeout(() => setShellSuspended(true), 300);
    return () => clearTimeout(id);
  }, [wantShellSuspend]);

  const isMobilePreview = useMobilePreview();

  // Forward every commit to window.__PERF__ when present (set up by
  // src/test/automation/perfInstrument.ts in test mode). The lookup is one
  // object access per commit when __PERF__ is absent — well below Profiler's
  // own overhead, which the React docs note is "small enough not to need
  // disabling in production." Keeping the Profiler unconditional means
  // measurement can be turned on with PERSONAS_TEST_PORT against any build.
  const onRootRender = useCallback<ProfilerOnRenderCallback>((...args) => {
    const perf = (window as unknown as { __PERF__?: { recordRender?: ProfilerOnRenderCallback } }).__PERF__;
    perf?.recordRender?.(...args);
    // Dev-only jank attribution. A commit this long synchronously blocks the
    // main thread — exactly what the freeze watchdog catches but can't name.
    // We log it AND stamp `lastAction` so the next heartbeat/freeze report
    // points at the slow commit (mount vs update + duration) instead of the
    // useless "appInit:start". 120ms ≈ ~7 dropped frames; below that it's noise.
    if (import.meta.env.DEV) {
      const [id, phase, actualDuration] = args;
      if (actualDuration > 120) {
        const detail = `render:${id}:${phase} ${Math.round(actualDuration)}ms`;
        console.warn(`[slow-commit] ${detail}`);
        _markAction?.(detail);
      }
    }
  }, []);

  return (
    <Profiler id="app-root" onRender={onRootRender}>
    <VibeThemeProvider>
      <AppKeyboardProvider>
        <ModalStackProvider>
        <DevMobilePreviewShortcut />
        <BrowserHostVisibility />
        {DevInspector && (
          <Suspense fallback={null}>
            <DevInspector />
          </Suspense>
        )}
        <ShortcutCheatSheet />
        <WorkspaceShortcuts />
        <KeyboardNavMode />
        <NavHistoryShortcuts />
        <LazyMotion features={loadMotionFeatures}>
        <MotionConfig reducedMotion={framerReducedMotion(isDocumentVisible, reduceMotionSetting)}>
          <AriaLiveProvider>
        <div
          className={`app-safe-area flex flex-col h-screen w-screen overflow-hidden bg-background text-foreground transition-opacity duration-150 ease-out ${fontReady ? 'opacity-100' : 'opacity-60'}`}
        >
          <a
            href="#main-content"
            className={`sr-only focus:not-sr-only focus:fixed focus:top-1 focus:left-1 focus:z-[9999] ${CARD_PADDING.compact} focus:rounded-input focus:bg-primary focus:text-primary-foreground focus:typo-body focus:font-medium focus:shadow-elevation-3 focus:outline-none focus:ring-2 focus:ring-ring`}
          >
            {t.chrome.skip_to_content}
          </a>
          <TitleBar />
          <FleetActivityStrip />
          {!consented && <FirstUseConsentModal onAccept={() => setConsented(true)} isVersionBump={isVersionBump} />}
          <UpdateBanner />
          <CliReadinessBanner />
          <AnimatePresence mode="wait" initial={false}>
            <m.div
              key={language}
              inert={shellSuspended || undefined}
              className={`flex flex-1 overflow-hidden${shellSuspended ? ' shell-suspended' : ''}`}
              initial={shouldAnimate ? { opacity: 0, y: 4 } : false}
              animate={{ opacity: 1, y: 0 }}
              exit={shouldAnimate ? { opacity: 0 } : { opacity: 1 }}
              transition={{ duration: shouldAnimate ? 0.18 : 0, ease: [0.22, 1, 0.36, 1] }}
            >
              <PersonasPage />
            </m.div>
          </AnimatePresence>
          {bgReady && (
            <>
              <SilentErrorBoundary name="BackgroundServices">
                <Suspense fallback={null}>
                  <BackgroundServices />
                </Suspense>
              </SilentErrorBoundary>
              {/* The always-mounted global overlays share a boundary so a render
                  crash in any one of them (tour, command palette, companion,
                  orb, notifications…) degrades to "overlays gone" instead of
                  propagating to the app-root boundary and unmounting the WHOLE
                  app to the static Sentry fallback (ship-loop item 27). Each
                  overlay is additionally its own OverlayIsland (boundary +
                  Suspense), so one bad chunk takes only itself; the group
                  boundary stays as the backstop. */}
              <SilentErrorBoundary name="GlobalOverlays">
                <Suspense fallback={null}>
                  <OverlayIsland name="healing-toast"><HealingToast /></OverlayIsland>
                  <OverlayIsland name="spend-alerts"><SpendAlertWatcher /></OverlayIsland>
                  <OverlayIsland name="alert-toasts"><AlertToastContainer /></OverlayIsland>
                  <OptionalOverlays />
                  <OverlayIsland name="command-palette"><CommandPaletteHost /></OverlayIsland>
                  {(!isEcoMode() || headerOverlay === 'notifications') && (
                    <OverlayIsland name="notification-center"><NotificationCenter /></OverlayIsland>
                  )}
                  <OverlayIsland name="decision-deck"><DecisionDeckHost /></OverlayIsland>
                  <OverlayIsland name="share-link"><ShareLinkHandler /></OverlayIsland>
                  {/* Athena's three overlays live and die with her switch.
                      Gated as a GROUP rather than each on its own: they are one
                      presence, and mounting any of them while she is off would
                      open subscriptions and timers for an assistant that is not
                      running. Her pages stay reachable either way, so the
                      control that brings her back is always there. */}
                  <AthenaGate>
                    <OverlayIsland name="companion-panel"><AthenaChatPanel /></OverlayIsland>
                    <OverlayIsland name="athena-orb"><AthenaOrbLayer /></OverlayIsland>
                    <OverlayIsland name="athena-guide"><AthenaGuideLayer /></OverlayIsland>
                  </AthenaGate>
                  {import.meta.env.DEV && <OverlayIsland name="studio-attention"><StudioAttention /></OverlayIsland>}
                  {/* Fleet is TWO mounts, and the split is load-bearing.
                      The grid OVERLAY is dev tooling, so it stays gated — in a
                      prod build `import.meta.env.DEV` folds to `false` and
                      Rollup drops the branch (and everything inside it).
                      The BOOTSTRAP must survive that, because Fleet itself is
                      not dev-only (minTier: TEAM) and the session listeners
                      feed shipping surfaces — the sidebar awaiting-input badge,
                      the memory-outbox ingest on session exit, the Rust
                      hibernate/live-slot policy. Gating them together silently
                      deleted the bootstrap from every shipped build; do not
                      re-fuse them. */}
                  {import.meta.env.DEV && <OverlayIsland name="fleet-grid"><FleetGridLayer /></OverlayIsland>}
                  <OverlayIsland name="notepad"><NotepadLayer /></OverlayIsland>
                  <OverlayIsland name="contest-live"><ContestLiveFeeder /></OverlayIsland>
                  <OverlayIsland name="fleet-bootstrap"><FleetBootstrap /></OverlayIsland>
                </Suspense>
              </SilentErrorBoundary>
            </>
          )}
          <ChartGradientDefs />
          <ToastContainer />
          {/* Live-mode corner pop-ups for incoming team-channel messages. */}
          <LiveChannelOverlay />
          {/* PROTOTYPE 2026-09-15: souls-like "goal implemented" title card. */}
          <GoalBannerHost />
          {/* Global host for the credential resource-scope picker.
              Mounted at App root so the picker outlives parent unmounts
              when Catalog dispatches GO_LIST, autopilot panels reset,
              or edit forms close after save. */}
          <ResourcePickerHost />
          {/* Phase 2: approval gate for run-requests from the web dashboard. */}
          <RemoteApprovalPrompt />
          {/* Direction 1: approval gate for cloud-app pairing requests. */}
          <PairApprovalModal />
          {import.meta.env.DEV && isMobilePreview && (
            <div className={`fixed top-1 right-1 z-[999] ${TOOLS_BTN_COMPACT} rounded-card bg-cyan-500/90 text-foreground typo-caption shadow-elevation-3 pointer-events-none select-none`}>
              {t.chrome.mobile_preview}
            </div>
          )}
        </div>
          </AriaLiveProvider>
        </MotionConfig>
        </LazyMotion>
        </ModalStackProvider>
      </AppKeyboardProvider>
    </VibeThemeProvider>
    </Profiler>
  );
}
