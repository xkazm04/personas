import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { setAnalyticsSink, sentrySink, noopSink, type ConversionEvent, type AnalyticsSink } from './sink';
import {
  ACTIVATION_FUNNEL,
  getInstallId,
  markActivation,
  getReachedActivations,
  hasReachedActivation,
  captureReferrerOnce,
  getReferrer,
  recordReferralOnce,
  __resetReferralForTests,
} from './activation';

// In-memory localStorage so the dedupe/persistence is exercised deterministically.
function installMemoryStorage() {
  const map = new Map<string, string>();
  const stub: Storage = {
    get length() {
      return map.size;
    },
    clear: () => map.clear(),
    getItem: (k) => (map.has(k) ? map.get(k)! : null),
    key: (i) => [...map.keys()][i] ?? null,
    removeItem: (k) => void map.delete(k),
    setItem: (k, v) => void map.set(k, String(v)),
  };
  vi.stubGlobal('localStorage', stub);
  // jsdom exposes window.localStorage; keep them the same object.
  if (typeof window !== 'undefined') {
    Object.defineProperty(window, 'localStorage', { value: stub, configurable: true });
  }
  return map;
}

let captured: ConversionEvent[] = [];
const capturingSink: AnalyticsSink = {
  feature: () => {},
  interaction: () => {},
  session: () => {},
  conversion: (e) => captured.push(e),
};

beforeEach(() => {
  installMemoryStorage();
  captured = [];
  setAnalyticsSink(capturingSink);
});

afterEach(() => {
  setAnalyticsSink(sentrySink);
  vi.unstubAllGlobals();
});

describe('activation funnel', () => {
  it('mints a stable, opaque install id', () => {
    const a = getInstallId();
    const b = getInstallId();
    expect(a).toBe(b);
    expect(a).not.toBe('ephemeral');
    expect(a.length).toBeGreaterThan(8);
  });

  it('fires a conversion the first time a milestone is marked, with the right ordinal', () => {
    const fired = markActivation('persona_created');
    expect(fired).toBe(true);
    expect(captured).toHaveLength(1);
    const ev = captured[0]!;
    expect(ev.step).toBe('persona_created');
    expect(ev.ordinal).toBe(ACTIVATION_FUNNEL.indexOf('persona_created') + 1);
    expect(ev.installId).toBe(getInstallId());
  });

  it('is fire-once per install — the same milestone never double-fires', () => {
    expect(markActivation('execution_completed')).toBe(true);
    expect(markActivation('execution_completed')).toBe(false);
    expect(markActivation('execution_completed')).toBe(false);
    expect(captured.filter((c) => c.step === 'execution_completed')).toHaveLength(1);
  });

  it('tracks reached milestones in funnel order', () => {
    markActivation('execution_completed');
    markActivation('persona_created');
    expect(hasReachedActivation('persona_created')).toBe(true);
    expect(hasReachedActivation('shared')).toBe(false);
    // returned in ACTIVATION_FUNNEL order regardless of insertion order
    expect(getReachedActivations()).toEqual(['persona_created', 'execution_completed']);
  });

  it('captures a referrer once and never overwrites it', () => {
    captureReferrerOnce('alice');
    captureReferrerOnce('bob');
    expect(getReferrer()).toBe('alice');
  });

  it('routes through the active sink, so telemetry-off (noop) fires nothing', () => {
    setAnalyticsSink(noopSink);
    expect(markActivation('shared')).toBe(true); // reached-state still advances
    expect(captured).toHaveLength(0); // ...but nothing reached the capturing sink
  });

  it('does not consume the funnel latch while telemetry is off — it reports on the first pass after opt-in', () => {
    setAnalyticsSink(noopSink);
    markActivation('persona_created');
    expect(hasReachedActivation('persona_created')).toBe(true);
    expect(captured).toHaveLength(0);

    // User turns telemetry back on; the next time the milestone is observed it
    // reports, exactly once, so this install keeps its row in the funnel.
    setAnalyticsSink(capturingSink);
    expect(markActivation('persona_created')).toBe(false); // not a new milestone
    expect(captured.map((c) => c.step)).toEqual(['persona_created']);
    markActivation('persona_created');
    expect(captured).toHaveLength(1); // ...and never twice
  });
});

// A FRESH LAUNCH, modelled with fresh module instances: nothing in boot has
// called the toggle, so the sink is whatever the module starts with. With
// telemetry off, Sentry is never initialised, so the sink must not claim to be
// delivering, and a milestone must keep its unreported latch for a later
// launch that has telemetry on.
describe('activation funnel at a fresh launch', () => {
  async function freshLaunch() {
    vi.resetModules();
    const sink = await import('./sink');
    const activation = await import('./activation');
    return { sink, activation };
  }

  it('with telemetry off and no toggle call, nothing is delivering and no milestone is spent', async () => {
    const store = installMemoryStorage();
    store.set('__personas_telemetry_enabled', 'false');
    const { sink, activation } = await freshLaunch();

    expect(sink.isSinkDelivering()).toBe(false);
    expect(activation.markActivation('persona_created')).toBe(true); // reached, locally
    expect(store.get('personas.activation_reported') ?? '[]').toBe('[]');
  });

  it('with telemetry on, boot arms Sentry and the milestone is reported once', async () => {
    const store = installMemoryStorage();
    const { sink, activation } = await freshLaunch();
    const seen: ConversionEvent[] = [];

    // main.tsx: initSentry succeeded -> arm the destination.
    sink.armAnalyticsDestination(true);
    expect(sink.getAnalyticsSink()).toBe(sink.sentrySink);
    expect(sink.isSinkDelivering()).toBe(true);
    sink.setAnalyticsSink({ ...sink.noopSink, conversion: (e) => seen.push(e) });
    activation.markActivation('persona_created');
    activation.markActivation('persona_created');
    expect(seen.map((e) => e.step)).toEqual(['persona_created']);
    expect(JSON.parse(store.get('personas.activation_reported') ?? '[]')).toEqual(['persona_created']);
  });

  it('turning telemetry on mid-session (Sentry never initialised) does not spend the latch', async () => {
    const store = installMemoryStorage();
    store.set('__personas_telemetry_enabled', 'false');
    const { sink, activation } = await freshLaunch();

    sink.applyTelemetrySink(true); // the Settings toggle, no restart
    expect(sink.isSinkDelivering()).toBe(false);
    activation.markActivation('shared');
    expect(store.get('personas.activation_reported') ?? '[]').toBe('[]');
  });
});

// Mocked at the IPC door, not at `@/api/agents/personas`: under vitest,
// concurrent dynamic imports of a module mocked by path resolved partly to the
// REAL module, so a per-module mock undercounted exactly the race tested here.
const invokeMock = vi.hoisted(() => vi.fn<(cmd: string, args?: unknown) => Promise<unknown>>());
vi.mock('@/lib/tauriInvoke', () => ({ invokeWithTimeout: invokeMock }));

function referralCalls() {
  return invokeMock.mock.calls.filter(([cmd]) => cmd === 'record_referral');
}

describe('referral attribution', () => {
  beforeEach(() => {
    __resetReferralForTests();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
  });

  async function settle() {
    await vi.dynamicImportSettled();
    await new Promise((r) => setTimeout(r, 20));
  }

  it('does not credit a referrer before the install reaches a milestone', async () => {
    captureReferrerOnce('alice');
    recordReferralOnce(); // the deep-link handler's immediate call
    await settle();
    expect(referralCalls()).toHaveLength(0);
  });

  it('credits once on the first milestone, even when a deep link races it', async () => {
    captureReferrerOnce('alice');
    markActivation('persona_created');
    recordReferralOnce();
    markActivation('execution_completed');
    await settle();
    expect(referralCalls()).toEqual([
      ['record_referral', { referrerCode: 'alice', installId: getInstallId() }],
    ]);
  });
});
