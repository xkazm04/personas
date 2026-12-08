/**
 * The app's one announcement door keeps its live-region nodes mounted and only
 * changes their text. A region re-keyed per message arrives as a new node that
 * already holds its text, which screen readers commonly do not voice.
 *
 * jsdom has no screen reader: these tests pin the DOM contract (node identity,
 * text mutations, timing), not speech.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, act } from '@testing-library/react';
import { AriaLiveProvider, useAnnounce, announceImperative } from '../AriaLiveProvider';

let announce: ReturnType<typeof useAnnounce> = () => {};
function Grab() {
  announce = useAnnounce();
  return null;
}

function advance(ms: number) {
  act(() => { vi.advanceTimersByTime(ms); });
}

beforeEach(() => { vi.useFakeTimers(); });
afterEach(() => { vi.useRealTimers(); });

describe('AriaLiveProvider', () => {
  it('keeps the polite region node and changes only its text', () => {
    render(<AriaLiveProvider><Grab /></AriaLiveProvider>);
    act(() => announce('First'));
    advance(200);
    const first = screen.getByRole('status');
    expect(first.textContent).toBe('First');

    act(() => announce('Second'));
    advance(200);
    const second = screen.getByRole('status');
    expect(second).toBe(first);
    expect(second.textContent).toBe('Second');
  });

  it('keeps the assertive region node too', () => {
    render(<AriaLiveProvider><Grab /></AriaLiveProvider>);
    act(() => announce('Failed once', 'assertive'));
    advance(200);
    const first = screen.getByRole('alert');
    act(() => announce('Failed twice', 'assertive'));
    advance(200);
    expect(screen.getByRole('alert')).toBe(first);
    expect(first.textContent).toBe('Failed twice');
  });

  it('re-voices a repeated message as two text mutations: clear, then set', () => {
    render(<AriaLiveProvider><Grab /></AriaLiveProvider>);
    act(() => announce('Saved'));
    advance(200);
    const region = screen.getByRole('status');
    expect(region.textContent).toBe('Saved');

    act(() => announce('Saved'));
    advance(0);
    expect(region.textContent).toBe('');
    advance(50);
    expect(region.textContent).toBe('Saved');
    expect(screen.getByRole('status')).toBe(region);
  });

  it('spaces queued messages 150 ms apart and drops none', () => {
    render(<AriaLiveProvider><Grab /></AriaLiveProvider>);
    act(() => {
      announce('One');
      announce('Two');
    });
    advance(50);
    expect(screen.getByRole('status').textContent).toBe('One');
    advance(100);
    // Next drain at 150 ms clears; its text lands 50 ms later.
    expect(screen.getByRole('status').textContent).toBe('');
    advance(49);
    expect(screen.getByRole('status').textContent).toBe('');
    advance(1);
    expect(screen.getByRole('status').textContent).toBe('Two');
  });

  it('announceImperative reaches the mounted provider', () => {
    render(<AriaLiveProvider><Grab /></AriaLiveProvider>);
    act(() => announceImperative('From a store', 'assertive'));
    advance(200);
    expect(screen.getByRole('alert').textContent).toBe('From a store');
  });

  it('clears the pending timer on unmount', () => {
    const { unmount } = render(<AriaLiveProvider><Grab /></AriaLiveProvider>);
    act(() => announce('Pending'));
    expect(vi.getTimerCount()).toBeGreaterThan(0);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });
});
