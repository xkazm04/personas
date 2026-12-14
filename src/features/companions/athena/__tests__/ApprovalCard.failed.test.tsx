import { describe, it, expect, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';

const api = vi.hoisted(() => ({ approve: vi.fn(), reject: vi.fn() }));
vi.mock('@/api/companion', () => ({
  companionApproveAction: api.approve,
  companionRejectAction: api.reject,
}));
vi.mock('../applyClientAction', () => ({ applyClientAction: vi.fn() }));

import { ApprovalCard } from '../ApprovalCard';

const approval = {
  id: 'a1',
  action: 'write_fact',
  rationale: 'because',
  paramsJson: '{}',
  createdAt: '2026-12-11 10:00:00',
  interruptedAt: null,
} as never;

describe('ApprovalCard after a failed action', () => {
  it('shows the failure and no live Approve / Reject, only a dismiss that closes it', async () => {
    api.approve.mockResolvedValue({ id: 'a1', status: 'approved_failed', message: 'Execution failed: disk full' });
    const onResolved = vi.fn();
    render(<ApprovalCard approval={approval} onResolved={onResolved} />);
    expect(screen.getByTestId('companion-approve')).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByTestId('companion-approve'));
    });

    expect(screen.queryByTestId('companion-approve')).toBeNull();
    expect(screen.queryByTestId('companion-reject')).toBeNull();
    expect(screen.getByText(/disk full/)).toBeInTheDocument();
    expect(onResolved).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId('companion-approval-dismiss'));
    expect(onResolved).toHaveBeenCalledWith('a1', 'approved_failed');
    expect(api.reject).not.toHaveBeenCalled();
  });
});
