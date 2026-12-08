// @vitest-environment node
import { describe, it, expect, beforeEach, vi } from 'vitest';

const { listen, typedListen } = vi.hoisted(() => ({ listen: vi.fn(), typedListen: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));
vi.mock('@/lib/eventRegistry', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/eventRegistry')>()),
  typedListen,
}));
vi.mock('@/api/fleet/fleet', () => ({
  listSessions: vi.fn(),
  setAutoHibernate: vi.fn().mockResolvedValue(undefined),
  setStateCutoffs: vi.fn().mockResolvedValue(undefined),
}));
vi.mock('@/api/fleet/queue', () => ({ fleetQueueSnapshot: vi.fn() }));

import { createFleetSlice, type FleetSlice } from '../fleetSlice';

const FLAG_KEY = '__personasFleetSessionListeners';

function slice(): FleetSlice {
  let state = {} as FleetSlice;
  const set = (p: unknown) => {
    state = { ...state, ...(typeof p === 'function' ? (p as (s: FleetSlice) => object)(state) : (p as object)) };
  };
  state = createFleetSlice(set as never, (() => state) as never, {} as never);
  return state;
}

async function settle() {
  for (let i = 0; i < 10; i++) await Promise.resolve();
}

beforeEach(() => {
  vi.clearAllMocks();
  delete (globalThis as Record<string, unknown>)[FLAG_KEY];
});

/**
 * The listeners are attached once per process behind a latch that was claimed
 * before any listen() resolved and never released. One rejected listen()
 * (bridge not ready at boot) left the latch set with that channel unattached,
 * so every later surface's "start listeners" was a no-op for the session and
 * the store stopped tracking fleet sessions live.
 */
describe('fleetStartSessionListeners — a failed attach can be retried', () => {
  it('releases the latch when an attach fails, and a later call re-attaches', async () => {
    const unlistens: Array<ReturnType<typeof vi.fn>> = [];
    const ok = () => { const u = vi.fn(); unlistens.push(u); return Promise.resolve(u); };
    listen
      .mockImplementationOnce(ok)
      .mockImplementationOnce(() => Promise.reject(new Error('event bridge not ready')))
      .mockImplementation(ok);
    typedListen.mockImplementation(ok);
    const s = slice();

    s.fleetStartSessionListeners();
    await settle();
    // The channels that did attach are detached again, so a retry cannot double them.
    expect(unlistens.slice(0, 2).every((u) => u.mock.calls.length === 1)).toBe(true);

    s.fleetStartSessionListeners();
    await settle();
    expect(listen).toHaveBeenCalledTimes(6);
    expect(typedListen).toHaveBeenCalledTimes(2);
  });

  it('stays a no-op after a fully successful attach', async () => {
    listen.mockResolvedValue(vi.fn());
    typedListen.mockResolvedValue(vi.fn());
    const s = slice();

    s.fleetStartSessionListeners();
    await settle();
    s.fleetStartSessionListeners();
    await settle();

    expect(listen).toHaveBeenCalledTimes(3);
    expect(typedListen).toHaveBeenCalledTimes(1);
  });
});

/**
 * Every path into `finished` is a parking verdict the registry applies WITHOUT
 * stamping `last_activity_ms` (registry.rs `apply_transition_parked`). The
 * state listener used to stamp "now" on every event, so a session the
 * unattended sweep finished read as active seconds ago in the fleet views.
 */
describe('FLEET_SESSION_STATE — last-activity stamp', () => {
  type Handler = (event: { payload: { session_id: string; state: string; reason?: string } }) => void;

  async function harness() {
    let state = {} as FleetSlice;
    const set = (p: unknown) => {
      state = { ...state, ...(typeof p === 'function' ? (p as (s: FleetSlice) => object)(state) : (p as object)) };
    };
    state = createFleetSlice(set as never, (() => state) as never, {} as never);
    const handlers = new Map<string, Handler>();
    listen.mockImplementation((name: string, h: Handler) => {
      handlers.set(name, h);
      return Promise.resolve(vi.fn());
    });
    typedListen.mockResolvedValue(vi.fn());
    state.fleetStartSessionListeners();
    await settle();
    const old = BigInt(1_000);
    state = {
      ...state,
      fleetSessions: [{ id: 's1', name: 'worker', state: 'awaiting_input', lastActivityMs: old } as never],
    };
    const emit = (st: string) => handlers.get('fleet-session-state')!({ payload: { session_id: 's1', state: st, reason: 'r' } });
    const row = () => state.fleetSessions.find((x) => x.id === 's1')!;
    return { emit, row, old };
  }

  it('a parked `finished` verdict leaves the row lastActivityMs unchanged', async () => {
    const { emit, row, old } = await harness();
    emit('finished');
    expect(row().state).toBe('finished');
    expect(row().stateReason).toBe('r');
    expect(row().lastActivityMs).toBe(old);
  });

  it('a running / awaiting_input event still refreshes the stamp', async () => {
    const { emit, row, old } = await harness();
    emit('running');
    expect(row().state).toBe('running');
    expect(row().lastActivityMs > old).toBe(true);
  });
});
