/**
 * An empty Pending tab after every review was decided is "caught up", not the
 * first-run hero with a Create Persona CTA; a filter that matches nothing is a
 * no-match state with a clear-filters action; and `resolved` rows (aged out by
 * the sweep, or filed by Athena) have their own tab.
 */
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const h = vi.hoisted(() => ({
  counts: { total: 0, pending: 0, approved: 0, rejected: 0, resolved: 0 },
  error: null as string | null,
  lastStatus: undefined as string | undefined,
}));

vi.mock('@/api/overview/reviews', () => ({
  getManualReviewCounts: vi.fn(async () => h.counts),
  deleteAllManualReviews: vi.fn(),
  seedMockManualReview: vi.fn(),
  gcStaleManualReviews: vi.fn(),
}));
vi.mock('../../hooks/useManualReviewQueue', () => ({
  useManualReviewQueue: ({ status }: { status?: string }) => {
    h.lastStatus = status;
    return {
      rows: [], counts: h.counts, loading: false, loadingMore: false, error: h.error,
      hasMore: false, reload: vi.fn(), sentinelRef: { current: null },
    };
  },
}));
vi.mock('../backlog/useBacklogQueue', () => ({ useBacklogQueue: () => ({ counts: null }) }));
vi.mock('../backlog/BacklogPanel', () => ({ BacklogPanel: () => null }));
vi.mock('../ReviewInboxPanel', () => ({ ReviewInboxPanel: () => null }));
vi.mock('../PendingDecisionList', () => ({ PendingDecisionList: () => null }));
vi.mock('../BulkActionBar', () => ({ BulkActionBar: () => null }));
vi.mock('../ReviewFilterTrailing', () => ({ ReviewFilterTrailing: () => null }));
vi.mock('@/features/overview/shared/emptyStatePrototype', () => ({
  IllustrationEmptyState: ({ content }: { content: { action?: { onClick: () => void } } }) => (
    content.action ? <button type="button" onClick={content.action.onClick}>empty-action</button> : null
  ),
}));
vi.mock('@/hooks/utility/timing/usePolling', () => ({
  usePolling: () => undefined,
  POLLING_CONFIG: { cloudReviews: { interval: 1000, maxBackoff: 1000 } },
}));
vi.mock('../../libs/decisionDeckDoors', () => ({ useReloadOnDeckClose: () => undefined }));
// The keys this change adds reach the locale only after the Director applies
// them: fall back to the key name so the test pins behaviour, not wording.
vi.mock('@/i18n/useTranslation', async (importOriginal) => {
  const real = await importOriginal<typeof import('@/i18n/useTranslation')>();
  return {
    ...real,
    useTranslation: () => {
      const r = real.useTranslation();
      const review = new Proxy(r.t.overview.review as Record<string, unknown>, {
        get: (o, k) => o[k as string] ?? `review.${String(k)}`,
      });
      return { ...r, t: { ...r.t, overview: { ...r.t.overview, review } } } as typeof r;
    },
  };
});

import ManualReviewList from '../ManualReviewList';

const set = (c: Partial<typeof h.counts>) => {
  h.counts = { total: 0, pending: 0, approved: 0, rejected: 0, resolved: 0, ...c };
};

beforeEach(() => {
  set({});
  h.error = null;
});

describe('ManualReviewList empty states', () => {
  it('no review ever filed: the first-run hero', () => {
    render(<ManualReviewList />);
    expect(screen.getByTestId('review-queue-empty')).toBeTruthy();
  });

  it('every review decided: Pending reads caught up, with no create-persona action', () => {
    set({ total: 240, approved: 200, rejected: 40 });
    render(<ManualReviewList />);
    expect(screen.getByTestId('review-queue-caught-up')).toBeTruthy();
    expect(screen.queryByText('empty-action')).toBeNull();
  });

  it('another filter matching nothing: no-match, whose action clears the filters', async () => {
    set({ total: 5, pending: 5 });
    render(<ManualReviewList />);
    fireEvent.click(screen.getByTestId('filter-btn-rejected'));
    // AnimatePresence mode="wait" lets the caught-up body exit first.
    expect(await screen.findByTestId('review-queue-no-match')).toBeTruthy();
    fireEvent.click(await screen.findByText('empty-action'));
    await waitFor(() => expect(h.lastStatus).toBeUndefined());
  });

  it('a failed fetch paints the error banner, never an empty state', () => {
    set({ total: 240, approved: 240 });
    h.error = 'IPC timed out';
    render(<ManualReviewList />);
    expect(screen.queryByTestId('review-queue-caught-up')).toBeNull();
    expect(screen.queryByTestId('review-queue-empty')).toBeNull();
    expect(screen.getByText('IPC timed out')).toBeTruthy();
  });

  it('has a resolved tab whose badge is the resolved count', () => {
    set({ total: 12, approved: 5, resolved: 7 });
    render(<ManualReviewList />);
    const tab = screen.getByTestId('filter-btn-resolved');
    expect(tab.textContent).toContain('7');
    fireEvent.click(tab);
    expect(h.lastStatus).toBe('resolved');
  });
});
