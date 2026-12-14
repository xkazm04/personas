import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';

const executePersona = vi.hoisted(() => vi.fn());
const getExecution = vi.hoisted(() => vi.fn());
const cloudExecutePersona = vi.hoisted(() => vi.fn());
vi.mock('@/api/agents/executions', () => ({ executePersona, getExecution }));
vi.mock('@/api/system/cloud', () => ({ cloudExecutePersona }));

import { useDeploymentTest } from '../useDeploymentTest';

// `cloud_execute_persona` returns the id of the local mirror row as submitted;
// its cloud runner later finalizes that row with the cloud run's outcome. The
// mocks below follow that contract.
const queued = { id: 'exec-1', status: 'queued', duration_ms: null, cost_usd: null, error_message: null };

beforeEach(() => {
  executePersona.mockReset();
  getExecution.mockReset();
  cloudExecutePersona.mockReset();
  cloudExecutePersona.mockResolvedValue('exec-1');
  vi.useFakeTimers();
});
afterEach(() => { vi.useRealTimers(); });

async function run(result: { current: ReturnType<typeof useDeploymentTest> }) {
  await act(async () => {
    const p = result.current.runTest('dep-1', 'p1');
    await vi.advanceTimersByTimeAsync(5_000);
    await p;
  });
}

describe('useDeploymentTest', () => {
  it('runs the test through the cloud door with the deployment persona, never locally', async () => {
    getExecution.mockResolvedValue({ ...queued, status: 'completed', duration_ms: 3, cost_usd: 0.002 });
    const { result } = renderHook(() => useDeploymentTest());
    await run(result);
    expect(cloudExecutePersona).toHaveBeenCalledTimes(1);
    expect(cloudExecutePersona.mock.calls[0]![0]).toBe('p1');
    // The cloud command parses its input as JSON.
    expect(() => JSON.parse(cloudExecutePersona.mock.calls[0]![1] as string)).not.toThrow();
    expect(executePersona).not.toHaveBeenCalled();
  });

  it('waits for the cloud run to land and reports its recorded duration and cost', async () => {
    getExecution
      .mockResolvedValueOnce(queued)
      .mockResolvedValueOnce({ ...queued, status: 'running' })
      .mockResolvedValueOnce({ ...queued, status: 'completed', duration_ms: 420, cost_usd: 0.01 });
    const { result } = renderHook(() => useDeploymentTest());
    await run(result);
    expect(getExecution).toHaveBeenCalledWith('exec-1', 'p1');
    expect(result.current.tests['dep-1']).toEqual({
      running: false,
      result: { status: 'pass', durationMs: 420, costUsd: 0.01, error: undefined },
    });
  });

  it('reports a cloud run that lands failed as fail with its error', async () => {
    getExecution.mockResolvedValue({ ...queued, status: 'failed', duration_ms: 9, cost_usd: 0, error_message: 'boom' });
    const { result } = renderHook(() => useDeploymentTest());
    await run(result);
    const r = result.current.tests['dep-1']!.result!;
    expect(r.status).toBe('fail');
    expect(r.error).toBe('boom');
  });

  it('reports a cloud refusal as fail with the reason and cost NOT recorded (null), never as free (0)', async () => {
    cloudExecutePersona.mockRejectedValue(new Error('Not connected to cloud orchestrator'));
    const { result } = renderHook(() => useDeploymentTest());
    await run(result);
    const r = result.current.tests['dep-1']!.result!;
    expect(r.status).toBe('fail');
    expect(r.error).toBe('Not connected to cloud orchestrator');
    // The TestResult contract: null = never recorded; 0 would read as a free run.
    expect(r.costUsd).toBeNull();
    expect(r.durationMs).toBeNull();
    expect(getExecution).not.toHaveBeenCalled();
  });

  it('reads an IPC rejection that is a plain AppError object, never "[object Object]"', async () => {
    cloudExecutePersona.mockRejectedValue({ kind: 'Internal', message: 'orchestrator down' });
    const { result } = renderHook(() => useDeploymentTest());
    await run(result);
    expect(result.current.tests['dep-1']!.result!.error).toBe('orchestrator down');
  });

  it('dismisses a result on demand', async () => {
    getExecution.mockResolvedValue({ ...queued, status: 'completed', duration_ms: 1, cost_usd: 0 });
    const { result } = renderHook(() => useDeploymentTest());
    await run(result);
    act(() => { result.current.dismissResult('dep-1'); });
    expect(result.current.tests['dep-1']).toBeUndefined();
  });
});
