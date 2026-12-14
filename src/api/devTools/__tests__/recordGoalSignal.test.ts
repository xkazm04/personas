// @vitest-environment node
// `recordGoalSignal` backs "Stop the team" (team_aborted) and the Run Desk
// auto-heal (auto_heal_attempt). It used to go through `safeInvoke` with a `{}`
// fallback, and the command had no Rust definition, so every call resolved an
// id-less `{}` that the store appended to `goalSignals` while nothing reached
// `dev_goal_signals`. A signal that did not land must reject.
import { beforeEach, describe, expect, it, vi } from 'vitest';

const calls: Array<[string, Record<string, unknown> | undefined]> = [];
let registered = true;
vi.mock('@/lib/tauriInvoke', () => ({
  invokeWithTimeout: vi.fn((cmd: string, args?: Record<string, unknown>) => {
    calls.push([cmd, args]);
    if (registered && cmd === 'dev_tools_record_goal_signal') {
      return Promise.resolve({ id: 'sig-1', goal_id: args?.goalId, signal_type: args?.signalType });
    }
    // Tauri's real rejection for an unregistered command.
    return Promise.reject(`Command ${cmd} not found`);
  }),
}));

import { recordGoalSignal } from '@/api/devTools/devTools';

describe('recordGoalSignal', () => {
  beforeEach(() => {
    calls.length = 0;
    registered = true;
  });

  it('rejects when the command is not registered instead of resolving {}', async () => {
    registered = false;
    await expect(recordGoalSignal('goal-1', 'team_aborted')).rejects.toBe(
      'Command dev_tools_record_goal_signal not found',
    );
  });

  it('sends the camelCase payload the Rust command declares and returns the stored row', async () => {
    const signal = await recordGoalSignal('goal-1', 'team_aborted', -2, 'Stopped', 'src-1');
    expect(signal.id).toBe('sig-1');
    expect(calls).toEqual([
      [
        'dev_tools_record_goal_signal',
        { goalId: 'goal-1', signalType: 'team_aborted', delta: -2, message: 'Stopped', sourceId: 'src-1' },
      ],
    ]);
  });
});
