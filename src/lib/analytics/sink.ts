/**
 * Analytics sink — the transport abstraction for usage events.
 *
 * The nav-tracking layer (`./index.ts`) emits structured events through the
 * *current* sink rather than calling Sentry directly. This is the seam that
 * keeps future backends pluggable without touching instrumentation:
 *
 *   - Option A (today): `sentrySink` — forwards to the existing Sentry path.
 *   - Option B (later):  a local-first SQLite sink (Tauri command upserts).
 *   - Option C (later):  a dedicated product-analytics sink (PostHog/Umami…).
 *
 * Swap the active sink with `setAnalyticsSink()`. Default is `noopSink` until
 * boot initialises Sentry and calls `armAnalyticsDestination()`.
 *
 * Privacy: events carry only section/tab/action *identifier strings* — never
 * user IDs, persona content, or credentials. The Sentry adapter additionally
 * runs every event through Sentry's `beforeSend` PII scrubber (see sentry.ts).
 */
import { trackFeature, trackInteraction, trackSessionSummary, trackConversion } from '../sentry';

/** A section or tab visit. */
export interface FeatureVisitEvent {
  /** SidebarSection identifier (e.g. "overview"). */
  section: string;
  /** Tab value within the section, if this is a tab switch. */
  tab?: string;
  /** "view" for a section landing, "tab_switch" for a tab change. */
  action: string;
}

/** A discrete, intentional interaction (button, wizard step, …). */
export interface InteractionEvent {
  category: string;
  action: string;
  label?: string;
}

/**
 * An activation-funnel conversion — a milestone reached for the FIRST time on
 * this install (`activation.ts` dedupes so each fires at most once). These are
 * the events a growth funnel (activation rate, time-to-value, K-factor) is
 * built from; nav/interaction events are too noisy for that.
 */
export interface ConversionEvent {
  /** Funnel step id, e.g. "persona_created" | "execution_completed" | "shared" | "imported". */
  step: string;
  /** 1-based position of this step in the activation funnel. */
  ordinal: number;
  /** Pseudonymous, opaque install id (random; not derived from anything personal). */
  installId: string;
}

/**
 * End-of-session rollup. Carries both what was visited (`counts`) and — the
 * point of the whole exercise — what was *never* visited (`sectionsIgnored`,
 * `tabsIgnored`), computed against the full catalog in `./summary.ts`.
 */
export interface SessionSummary {
  /** Per-key visit counts: bare section name, or `<dimKey>:<value>` for tabs. */
  counts: Record<string, number>;
  /** Sum of all counts. */
  totalVisits: number;
  sectionsVisited: string[];
  sectionsIgnored: string[];
  sectionsTotal: number;
  tabsVisited: string[];
  tabsIgnored: string[];
  tabsTotal: number;
}

export interface AnalyticsSink {
  feature(event: FeatureVisitEvent): void;
  interaction(event: InteractionEvent): void;
  session(summary: SessionSummary): void;
  conversion(event: ConversionEvent): void;
}

/** Default sink: forwards usage events to the existing Sentry pipeline. */
export const sentrySink: AnalyticsSink = {
  feature: (e) => trackFeature(e.section, e.tab, e.action),
  interaction: (e) => trackInteraction(e.category, e.action, e.label),
  session: (s) => trackSessionSummary(s),
  conversion: (e) => trackConversion(e.step, e.ordinal, e.installId),
};

/** Sink that discards everything — used when telemetry is off or in tests. */
export const noopSink: AnalyticsSink = {
  feature: () => {},
  interaction: () => {},
  session: () => {},
  conversion: () => {},
};

/**
 * Has boot brought up the real destination (Sentry initialised) this
 * session? Only `main.tsx` arms it, and only when telemetry is on at launch.
 * Until then nothing is a destination: the old default (`sentrySink` from
 * module load) left a telemetry-OFF launch "delivering" to an uninitialised
 * Sentry, which discarded every event while the activation code took the
 * delivery as real and spent each one-time milestone on it.
 */
let destinationArmed = false;

/** Silent until boot arms the destination (see `armAnalyticsDestination`). */
let current: AnalyticsSink = noopSink;

/** The active sink. Instrumentation routes every event through this. */
export function getAnalyticsSink(): AnalyticsSink {
  return current;
}

/**
 * Is a real destination armed? The null sink is *chosen silence* (telemetry
 * off), and that is a different fact from a live destination: a once-per-install
 * milestone must not burn its latch on a sink that discards by design. This is
 * a local consent query answered by the composition point — never a delivery
 * acknowledgement the product waits on.
 */
export function isSinkDelivering(): boolean {
  return current !== noopSink;
}

/** Swap the active sink (e.g. to a local-first or product-analytics backend). */
export function setAnalyticsSink(sink: AnalyticsSink): void {
  current = sink;
}

/**
 * Point the active sink at a telemetry-preference change made mid-session.
 * Turning telemetry OFF routes usage events to `noopSink` so tracking stops
 * immediately — no restart needed; turning it back ON restores `sentrySink`.
 *
 * Scope: *usage analytics only*. Sentry error reporting and the navigation
 * subscription are established once at startup (`main.tsx`, gated on
 * `isTelemetryEnabled()`). So enabling telemetry that started OFF this session
 * still needs a restart before anything is reported: Sentry was never
 * initialised, so the sink stays `noopSink` (not delivering) and milestones
 * reached meanwhile keep their unreported latch until a launch that arms it.
 */
export function applyTelemetrySink(enabled: boolean): void {
  setAnalyticsSink(enabled && destinationArmed ? sentrySink : noopSink);
}

/**
 * Boot's one call, made after `initSentry` succeeded: the destination is now
 * real, so route usage events to it if telemetry is (still) on. A launch with
 * telemetry off never calls this, and its sink stays `noopSink`.
 */
export function armAnalyticsDestination(enabled: boolean): void {
  destinationArmed = true;
  applyTelemetrySink(enabled);
}

/** Test hook: forget the boot arming so a test can model a fresh launch. */
export function __resetAnalyticsDestinationForTests(): void {
  destinationArmed = false;
  current = noopSink;
}
