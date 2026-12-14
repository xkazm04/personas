import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { TurnFailureNote } from './TurnFailureNote';

describe('TurnFailureNote', () => {
  it('announces a failed turn and re-sends THAT message text', () => {
    const onSend = vi.fn();
    render(<TurnFailureNote failure="failed" askText="what is blocking the release?" canRetry onSend={onSend} />);
    expect(screen.getByRole('status')).toBeTruthy();
    fireEvent.click(screen.getByTestId('companion-fusion-turn-retry'));
    expect(onSend).toHaveBeenCalledExactlyOnceWith('what is blocking the release?');
  });

  it('tells a cut-off turn apart from a failed one without changing the retry', () => {
    const { rerender } = render(<TurnFailureNote failure="failed" askText="a" canRetry onSend={() => {}} />);
    const failedMark = screen.getByRole('status').querySelector('[data-failure]')?.getAttribute('data-failure');
    rerender(<TurnFailureNote failure="interrupted" askText="a" canRetry onSend={() => {}} />);
    const cutMark = screen.getByRole('status').querySelector('[data-failure]')?.getAttribute('data-failure');
    expect(failedMark).toBe('failed');
    expect(cutMark).toBe('interrupted');
  });

  it('offers no retry once the operator has moved on', () => {
    render(<TurnFailureNote failure="interrupted" askText="old question" canRetry={false} onSend={() => {}} />);
    expect(screen.getByRole('status')).toBeTruthy();
    expect(screen.queryByTestId('companion-fusion-turn-retry')).toBeNull();
  });
});
