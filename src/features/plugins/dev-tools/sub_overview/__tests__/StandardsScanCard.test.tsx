import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, render, screen, fireEvent, waitFor } from '@testing-library/react';
import type { DevStandard } from '@/lib/bindings/DevStandard';

// A `missing` rule carries a recommendation — an actionable defect. The card
// must be able to hand it to the Run Desk queue; a `present` rule must not
// offer the control at all.

const createTask = vi.hoisted(() => vi.fn());
const runStandardsScanApi = vi.hoisted(() => vi.fn());
const toastCatchSpy = vi.hoisted(() => vi.fn());
const setPendingTaskFocusId = vi.fn();
const setDevToolsTab = vi.fn();
const fetchStandards = vi.fn(async () => undefined);
const runStandardsScan = vi.fn(async () => undefined);

let standards: DevStandard[] = [];

vi.mock('@/api/devTools/devTools', () => ({ createTask, runStandardsScan: runStandardsScanApi }));
vi.mock('@/lib/silentCatch', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/silentCatch')>()),
  toastCatch: (ctx: string) => (err: unknown) => toastCatchSpy(ctx, err),
}));

vi.mock('@/stores/systemStore', () => ({
  useSystemStore: (selector: (s: Record<string, unknown>) => unknown) =>
    selector({ standards, fetchStandards, runStandardsScan, setPendingTaskFocusId, setDevToolsTab }),
}));

// The status listener is captured so a test can play the backend's event.
const statusListener = vi.hoisted(() => ({ current: null as null | ((p: unknown) => void) }));
vi.mock('@/hooks/useTauriEvent', () => ({
  useTypedTauriEvent: (_name: string, handler: (p: unknown) => void) => { statusListener.current = handler; },
}));

// `standards_scan_failed` / `standards_scan_failed_previous` are reported to the
// Director and not yet in en.json; the fixture carries their English.
vi.mock('@/i18n/useTranslation', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/i18n/useTranslation')>();
  return {
    ...actual,
    useTranslation: () => {
      const real = actual.useTranslation();
      return {
        ...real,
        t: {
          ...real.t,
          plugins: {
            ...real.t.plugins,
            dev_projects: {
              ...real.t.plugins.dev_projects,
              standards_scan_failed: 'The scan failed: {reason}',
              standards_scan_failed_previous: 'The results below are from the previous scan.',
            },
          },
        },
      };
    },
  };
});

import { resolveError } from '@/lib/errors/errorRegistry';
import { StandardsScanCard } from '../StandardsScanCard';

function standard(over: Partial<DevStandard>): DevStandard {
  return {
    id: 'std-1',
    project_id: 'p1',
    scan_id: null,
    rule_key: 'lint.config',
    category: 'precommit',
    title: 'Lint config present',
    status: 'missing',
    severity: 'warn',
    evidence: null,
    recommendation: 'Add an eslint config and wire it into pre-commit.',
    created_at: '2026-09-17T09:00:00Z',
    updated_at: '2026-09-17T09:00:00Z',
    ...over,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  createTask.mockResolvedValue({ id: 'task-9' });
  standards = [
    standard({}),
    standard({ id: 'std-2', title: 'README present', status: 'present', recommendation: null }),
  ];
});

describe('StandardsScanCard dispatch', () => {
  it('queues a task from a missing rule and focuses it on the Run Desk', async () => {
    render(<StandardsScanCard projectId="p1" />);

    const buttons = screen.getAllByRole('button', { name: /queue task/i });
    expect(buttons).toHaveLength(1); // the present rule offers nothing

    fireEvent.click(buttons[0]!);

    await waitFor(() => expect(createTask).toHaveBeenCalledTimes(1));
    expect(createTask).toHaveBeenCalledWith(
      'Lint config present',
      'p1',
      'Add an eslint config and wire it into pre-commit.',
    );
    await waitFor(() => expect(setPendingTaskFocusId).toHaveBeenCalledWith('task-9'));
    expect(setDevToolsTab).toHaveBeenCalledWith('task-runner');
  });

  it('offers no dispatch when every rule is present', () => {
    standards = [standard({ status: 'present', recommendation: null })];
    render(<StandardsScanCard projectId="p1" />);

    expect(screen.queryByRole('button', { name: /queue task/i })).toBeNull();
  });
});

describe('StandardsScanCard scan start', () => {
  it('a scan that fails to start re-enables the button and reports the failure', async () => {
    runStandardsScanApi.mockRejectedValue({ error: 'project root not found', kind: 'not_found' });
    render(<StandardsScanCard projectId="p1" />);

    const run = screen.getByRole('button', { name: /scan/i });
    fireEvent.click(run);

    await waitFor(() => expect(toastCatchSpy).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.getByRole('button', { name: /scan/i })).not.toBeDisabled());
  });

  it('a scan that fails says so beside the kept previous rows', () => {
    render(<StandardsScanCard projectId="p1" />);
    act(() => { statusListener.current?.({ project_id: 'p1', status: 'error', error: 'boom' }); });

    const line = screen.getByTestId('standards-scan-failed');
    expect(line.textContent).toContain(`The scan failed: ${resolveError('boom').message}`);
    expect(line.textContent).toContain('from the previous scan');
    // The previous rows are still drawn.
    expect(screen.getByText('Lint config present')).toBeInTheDocument();
  });

  it('a first scan that fails does not read as "no scan yet"', () => {
    standards = [];
    render(<StandardsScanCard projectId="p1" />);
    const emptyText = screen.getByText(/./, { selector: 'p' }).textContent;
    act(() => { statusListener.current?.({ project_id: 'p1', status: 'error', error: 'boom' }); });

    expect(screen.getByTestId('standards-scan-failed')).toBeInTheDocument();
    expect(screen.queryByText(emptyText!)).toBeNull();
    expect(screen.getByTestId('standards-scan-failed').textContent).not.toContain('previous scan');
  });

  it('the failure line clears when the next scan starts and when one completes', async () => {
    runStandardsScanApi.mockResolvedValue({ scan_id: 's2' });
    render(<StandardsScanCard projectId="p1" />);
    act(() => { statusListener.current?.({ project_id: 'p1', status: 'error', error: 'boom' }); });
    expect(screen.getByTestId('standards-scan-failed')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /scan/i }));
    await waitFor(() => expect(screen.queryByTestId('standards-scan-failed')).toBeNull());

    act(() => { statusListener.current?.({ project_id: 'p1', status: 'error', error: 'boom' }); });
    expect(screen.getByTestId('standards-scan-failed')).toBeInTheDocument();
    act(() => { statusListener.current?.({ project_id: 'p1', status: 'complete', count: 12 }); });
    expect(screen.queryByTestId('standards-scan-failed')).toBeNull();
  });

  it('a started scan stays busy until its status event arrives', async () => {
    runStandardsScanApi.mockResolvedValue({ scan_id: 's1' });
    render(<StandardsScanCard projectId="p1" />);

    fireEvent.click(screen.getByRole('button', { name: /scan/i }));
    await waitFor(() => expect(runStandardsScanApi).toHaveBeenCalledWith('p1'));
    expect(screen.getByRole('button', { name: /scan/i })).toBeDisabled();
    expect(toastCatchSpy).not.toHaveBeenCalled();
  });
});
