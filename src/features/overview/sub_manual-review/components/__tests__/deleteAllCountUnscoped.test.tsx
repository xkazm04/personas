/**
 * "Delete all N reviews" must state what the command deletes. The command takes
 * no persona argument (it removes every agent's reviews), so with a persona
 * filter active the dialog count is the UNSCOPED total, not the filtered L0
 * count. After the delete, a toast states the number the backend returned.
 */
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const h = vi.hoisted(() => ({
  getManualReviewCounts: vi.fn(),
  deleteAllManualReviews: vi.fn(),
  addToast: vi.fn(),
  scopedTotal: 3,
}));

const counts = (total: number) => ({ total, pending: total, approved: 0, rejected: 0, resolved: 0 });

vi.mock('@/api/overview/reviews', () => ({
  getManualReviewCounts: (...a: unknown[]) => h.getManualReviewCounts(...a),
  deleteAllManualReviews: () => h.deleteAllManualReviews(),
  seedMockManualReview: vi.fn(),
  gcStaleManualReviews: vi.fn(),
}));

// The queue's L0 counts are persona-scoped: 3 for p1, 10 unfiltered.
vi.mock('../../hooks/useManualReviewQueue', () => ({
  useManualReviewQueue: ({ personaId }: { personaId?: string }) => ({
    rows: [],
    counts: counts(personaId ? h.scopedTotal : 10),
    loading: false,
    loadingMore: false,
    error: null,
    hasMore: false,
    reload: vi.fn(),
    sentinelRef: { current: null },
  }),
}));

vi.mock('../backlog/useBacklogQueue', () => ({ useBacklogQueue: () => ({ counts: null }) }));
vi.mock('../backlog/BacklogPanel', () => ({ BacklogPanel: () => null }));
vi.mock('../ReviewInboxPanel', () => ({ ReviewInboxPanel: () => null }));
vi.mock('../PendingDecisionList', () => ({ PendingDecisionList: () => null }));
vi.mock('../BulkActionBar', () => ({ BulkActionBar: () => null }));
vi.mock('../ReviewFilterTrailing', () => ({
  ReviewFilterTrailing: ({ onPersonaChange }: { onPersonaChange: (id: string) => void }) => (
    <button type="button" onClick={() => onPersonaChange('p1')}>pick-p1</button>
  ),
}));
vi.mock('@/features/overview/shared/emptyStatePrototype', () => ({ IllustrationEmptyState: () => null }));
vi.mock('@/hooks/utility/timing/usePolling', () => ({
  usePolling: () => undefined,
  POLLING_CONFIG: { cloudReviews: { interval: 1000, maxBackoff: 1000 } },
}));
vi.mock('../../libs/decisionDeckDoors', () => ({ useReloadOnDeckClose: () => undefined }));
vi.mock('@/stores/toastStore', () => ({
  useToastStore: { getState: () => ({ addToast: h.addToast }) },
}));
vi.mock('@/features/shared/components/feedback/ConfirmDialog', () => ({
  ConfirmDialog: ({ body, onConfirm }: { body?: string; onConfirm: () => void }) => (
    <div>
      <p data-testid="delete-all-body">{body}</p>
      <button type="button" onClick={onConfirm}>confirm-delete</button>
    </div>
  ),
}));
// The two review keys this change adds reach the locale only after the
// Director applies them: fall back to the key name so the test pins behaviour.
vi.mock('@/i18n/useTranslation', async (importOriginal) => {
  const real = await importOriginal<typeof import('@/i18n/useTranslation')>();
  return {
    ...real,
    useTranslation: () => {
      const r = real.useTranslation();
      const review = new Proxy(r.t.overview.review as Record<string, unknown>, {
        get: (o, k) => o[k as string] ?? `{count} review.${String(k)}`,
      });
      return { ...r, t: { ...r.t, overview: { ...r.t.overview, review } } } as typeof r;
    },
  };
});

import ManualReviewList from '../ManualReviewList';

beforeEach(() => {
  h.getManualReviewCounts.mockReset();
  h.deleteAllManualReviews.mockReset();
  h.addToast.mockReset();
  h.scopedTotal = 3;
  // Unscoped (no persona argument) answers 10; a persona-scoped read 3.
  h.getManualReviewCounts.mockImplementation(async (personaId?: string) => counts(personaId ? 3 : 10));
});

describe('ManualReviewList delete all', () => {
  it('with a persona filter, the dialog states the unscoped total and the toast the deleted count', async () => {
    h.deleteAllManualReviews.mockResolvedValue(9);
    render(<ManualReviewList />);
    fireEvent.click(screen.getByText('pick-p1'));

    const deleteButton = await screen.findAllByRole('button', { name: /delete/i });
    await act(async () => { fireEvent.click(deleteButton[0]!); });

    const body = await screen.findByTestId('delete-all-body');
    expect(body.textContent).toContain('10');
    expect(body.textContent).not.toContain('3');
    // The read behind the dialog is the unscoped one.
    expect(h.getManualReviewCounts).toHaveBeenLastCalledWith();

    await act(async () => { fireEvent.click(screen.getByText('confirm-delete')); });
    await waitFor(() => expect(h.deleteAllManualReviews).toHaveBeenCalledTimes(1));
    expect(h.addToast).toHaveBeenCalledWith(expect.stringContaining('9'), 'success', 2400);
  });

  it('shows the delete button when only other agents have reviews', async () => {
    h.scopedTotal = 0;
    h.getManualReviewCounts.mockImplementation(async (personaId?: string) => counts(personaId ? 0 : 4));
    render(<ManualReviewList />);
    fireEvent.click(screen.getByText('pick-p1'));
    await waitFor(() => expect(h.getManualReviewCounts).toHaveBeenCalledWith());
    expect(await screen.findAllByRole('button', { name: /delete/i })).not.toHaveLength(0);
  });
});
