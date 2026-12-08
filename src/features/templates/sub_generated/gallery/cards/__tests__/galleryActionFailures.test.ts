import { describe, it, expect, vi, beforeEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';

const toastHandler = vi.fn();
const toastCatch = vi.fn((_context: string) => toastHandler);
vi.mock('@/lib/silentCatch', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/silentCatch')>()),
  toastCatch: (context: string) => toastCatch(context),
}));

const deleteDesignReview = vi.fn();
const cleanupDuplicateReviews = vi.fn();
vi.mock('@/api/overview/reviews', () => ({
  deleteDesignReview: (id: string) => deleteDesignReview(id),
  cleanupDuplicateReviews: () => cleanupDuplicateReviews(),
  backfillServiceFlow: vi.fn(async () => {}),
  backfillRelatedTools: vi.fn(async () => {}),
}));
vi.mock('../../../shared/useConnectorReadiness', () => ({
  useConnectorReadiness: () => ({ readiness: new Map() }),
}));

import { useGalleryActions } from '../useGalleryActions';

// invokeWithTimeout rejects with a serialized AppError object, not an Error.
const IPC_REJECTION = { error: 'database is locked', kind: 'Database' };

describe('gallery admin actions report failures', () => {
  beforeEach(() => {
    toastHandler.mockReset();
    toastCatch.mockClear();
    deleteDesignReview.mockReset();
    cleanupDuplicateReviews.mockReset();
  });

  it('a failed template delete reaches the toast door and skips the refresh', async () => {
    deleteDesignReview.mockRejectedValue(IPC_REJECTION);
    const refresh = vi.fn();
    const { result } = renderHook(() => useGalleryActions([], 0, 'recent', [], [], refresh));
    await act(async () => { await result.current.handleDeleteReview('r1'); });
    expect(toastHandler).toHaveBeenCalledWith(IPC_REJECTION);
    expect(refresh).not.toHaveBeenCalled();
  });

  it('a failed duplicate cleanup reaches the toast door and clears its busy flag', async () => {
    cleanupDuplicateReviews.mockRejectedValue(IPC_REJECTION);
    const { result } = renderHook(() => useGalleryActions([], 0, 'recent', [], [], vi.fn()));
    await act(async () => { await result.current.handleCleanupDuplicates(); });
    expect(toastHandler).toHaveBeenCalledWith(IPC_REJECTION);
    expect(result.current.isCleaningUp).toBe(false);
  });

  it('a delete request does not delete until it is confirmed, and cancel never does', async () => {
    deleteDesignReview.mockResolvedValue(undefined);
    const refresh = vi.fn();
    const items = [{ id: 'r1', test_case_name: 'Inbox Triage' }] as unknown as Parameters<typeof useGalleryActions>[0];
    const { result } = renderHook(() => useGalleryActions(items, 1, 'recent', [], [], refresh));

    act(() => { result.current.requestDelete('r1'); });
    expect(deleteDesignReview).not.toHaveBeenCalled();
    expect(result.current.pendingDelete).toEqual({ id: 'r1', name: 'Inbox Triage' });

    act(() => { result.current.cancelDelete(); });
    expect(result.current.pendingDelete).toBeNull();
    expect(deleteDesignReview).not.toHaveBeenCalled();

    const onDeleted = vi.fn();
    act(() => { result.current.requestDelete('r1'); });
    await act(async () => { await result.current.confirmDelete(onDeleted); });
    expect(deleteDesignReview).toHaveBeenCalledWith('r1');
    expect(onDeleted).toHaveBeenCalledWith('r1');
    expect(result.current.pendingDelete).toBeNull();
  });

  it('a rejected delete does not run the follow-through (the template stays in the compare tray)', async () => {
    deleteDesignReview.mockRejectedValue(IPC_REJECTION);
    const { result } = renderHook(() => useGalleryActions([], 0, 'recent', [], [], vi.fn()));
    const onDeleted = vi.fn();
    act(() => { result.current.requestDelete('r1', 'Inbox Triage'); });
    await act(async () => { await result.current.confirmDelete(onDeleted); });
    expect(toastHandler).toHaveBeenCalledWith(IPC_REJECTION);
    expect(onDeleted).not.toHaveBeenCalled();
    // Closed so the error toast is not hidden under the portal dialog.
    expect(result.current.pendingDelete).toBeNull();
  });

  it('keeps handleDeleteReview stable across renders (it is a memoized row prop)', () => {
    const refresh = vi.fn();
    const { result, rerender } = renderHook(() => useGalleryActions([], 0, 'recent', [], [], refresh));
    const first = result.current.handleDeleteReview;
    rerender();
    expect(result.current.handleDeleteReview).toBe(first);
  });
});
