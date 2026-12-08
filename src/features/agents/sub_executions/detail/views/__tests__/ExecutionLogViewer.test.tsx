import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, act, waitFor } from '@testing-library/react';

vi.mock('@/api/agents/executions', () => ({ getExecutionLogLines: vi.fn() }));
vi.mock('@/hooks/utility/interaction/useCopyToClipboard', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/hooks/utility/interaction/useCopyToClipboard')>()),
  copyText: vi.fn(() => Promise.resolve()),
}));

import * as executionsApi from '@/api/agents/executions';
import * as clipboard from '@/hooks/utility/interaction/useCopyToClipboard';
import { ExecutionLogViewer } from '../ExecutionLogViewer';
import { REPLAY_MAX_LINES } from '../../../replay/fetchReplayLines';

const getExecutionLogLinesMock = vi.mocked(executionsApi.getExecutionLogLines);
const copyTextMock = vi.mocked(clipboard.copyText);

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((res) => { resolve = res; });
  return { promise, resolve };
}

beforeEach(() => {
  getExecutionLogLinesMock.mockReset();
  copyTextMock.mockClear();
});

/**
 * The repo's spinner boundary reserves a spinner for a CONTROL the user just
 * pressed; a surface fetching its data gets a calm geometry-matched ghost under
 * permanent chrome. This region used to render `<Loader2 className="animate-spin"/>`
 * while the log fetched — the banned half of that pair — after the three sibling
 * surfaces in the same context had already been converted.
 */
describe('ExecutionLogViewer log-region loading state', () => {
  it('ghosts the log region instead of spinning while the fetch is in flight', async () => {
    const fetch = deferred<string[]>();
    getExecutionLogLinesMock.mockReturnValue(fetch.promise);

    const { container } = render(
      <ExecutionLogViewer executionId="e1" personaId="p1" />,
    );
    // The disclosure toggle is the only button carrying aria-expanded; the
    // sibling CopyButton also matches on an accessible name containing "log".
    const toggle = container.querySelector('button[aria-expanded]') as HTMLButtonElement;

    await act(async () => {
      toggle.click();
      await Promise.resolve();
    });

    // A calm ghost, announced once for assistive tech...
    expect(screen.getByRole('status')).toBeTruthy();
    // ...and not a spinner.
    expect(container.querySelectorAll('.animate-spin')).toHaveLength(0);

    await act(async () => {
      fetch.resolve(['line one', 'line two']);
      await fetch.promise;
    });

    expect(screen.queryByRole('status')).toBeNull();
    expect(screen.getByText('line one')).toBeTruthy();
  });

  it('keeps the disclosure chrome rendered while the region ghosts', async () => {
    const fetch = deferred<string[]>();
    getExecutionLogLinesMock.mockReturnValue(fetch.promise);

    const { container } = render(<ExecutionLogViewer executionId="e1" personaId="p1" />);
    const toggle = container.querySelector('button[aria-expanded]') as HTMLButtonElement;

    await act(async () => {
      toggle.click();
      await Promise.resolve();
    });

    // Law 1: a fetch ghosts UNDER the permanent chrome, never instead of it.
    expect(container.querySelector('button[aria-expanded]')).toBeTruthy();
    expect(toggle.getAttribute('aria-expanded')).toBe('true');
  });
});

/**
 * The viewer loaded ONE 500-line page from offset 0 and stopped, and Copy
 * handed over the same page as if it were the log. A long run's failure sits at
 * the end, which is exactly the part that was cut, and nothing said so.
 */
describe('ExecutionLogViewer long logs', () => {
  /** A paged backend over `total` lines named `line 1`..`line N`. */
  function serveLog(total: number) {
    getExecutionLogLinesMock.mockImplementation(async (_id, _p, offset = 0, limit = 500) => {
      const end = Math.min(total, offset + limit);
      return Array.from({ length: Math.max(0, end - offset) }, (_, i) => `line ${offset + i + 1}`);
    });
  }

  async function expand(container: HTMLElement) {
    const toggle = container.querySelector('button[aria-expanded]') as HTMLButtonElement;
    await act(async () => { toggle.click(); });
    await waitFor(() => expect(screen.queryByRole('status')).toBeNull());
  }

  it('renders the last line of a 1,200-line log, and keeps the DOM bounded', async () => {
    serveLog(1200);
    const { container } = render(<ExecutionLogViewer executionId="e1" personaId="p1" />);
    await expand(container);

    expect(screen.getByText('line 1200')).toBeTruthy();
    // Tail-first: at most one window of rows in the DOM.
    expect(container.querySelectorAll('.typo-code > div').length).toBeLessThanOrEqual(500);
    expect(screen.queryByText('line 1')).toBeNull();
    expect(screen.getByTestId('log-tail-notice')).toBeTruthy();
    expect(screen.queryByTestId('log-ceiling-notice')).toBeNull();
  });

  it('copies every line, not the first page', async () => {
    serveLog(1200);
    const { container } = render(<ExecutionLogViewer executionId="e1" personaId="p1" />);
    const copy = container.querySelectorAll('button')[1] as HTMLButtonElement;
    await act(async () => { copy.click(); });
    await waitFor(() => expect(copyTextMock).toHaveBeenCalledTimes(1));

    const payload = copyTextMock.mock.calls[0]![0] as string;
    expect(payload.split('\n')).toHaveLength(1200);
    expect(payload.endsWith('line 1200')).toBe(true);
  });

  it('announces the line ceiling whenever a clipped log can be copied', async () => {
    serveLog(REPLAY_MAX_LINES + 700);
    const { container } = render(<ExecutionLogViewer executionId="e1" personaId="p1" />);
    const copy = container.querySelectorAll('button')[1] as HTMLButtonElement;
    await act(async () => { copy.click(); });
    await waitFor(() => expect(copyTextMock).toHaveBeenCalledTimes(1));

    // Collapsed, yet the notice is on screen beside the Copy that used it.
    expect(screen.getByTestId('log-ceiling-notice')).toBeTruthy();
    expect((copyTextMock.mock.calls[0]![0] as string).split('\n')).toHaveLength(REPLAY_MAX_LINES);
  });
});
