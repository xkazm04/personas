import { describe, it, expect } from 'vitest';
import { formatInterval } from '../formatters';

describe('formatInterval', () => {
  it('keeps the seconds part above one minute', () => {
    expect(formatInterval(90)).toBe('1 minute 30 seconds');
    expect(formatInterval(150)).toBe('2 minutes 30 seconds');
    expect(formatInterval(61)).toBe('1 minute 1 second');
  });

  it('renders all three parts when all are present', () => {
    expect(formatInterval(3661)).toBe('1 hour 1 minute 1 second');
    expect(formatInterval(3601)).toBe('1 hour 1 second');
  });

  it('leaves whole-minute and whole-hour values unchanged', () => {
    expect(formatInterval(60)).toBe('1 minute');
    expect(formatInterval(300)).toBe('5 minutes');
    expect(formatInterval(3600)).toBe('1 hour');
    expect(formatInterval(5400)).toBe('1 hour 30 minutes');
    expect(formatInterval(7200)).toBe('2 hours');
  });

  it('formats sub-minute values as seconds', () => {
    expect(formatInterval(1)).toBe('1 second');
    expect(formatInterval(45)).toBe('45 seconds');
    expect(formatInterval(0)).toBe('0 seconds');
  });

  it('never prints NaN or a fraction', () => {
    expect(formatInterval(90.7)).toBe('1 minute 30 seconds');
    expect(formatInterval(59.9)).toBe('59 seconds');
    expect(formatInterval(Number.NaN)).toBe('-');
    expect(formatInterval(Number.POSITIVE_INFINITY)).toBe('-');
    expect(formatInterval(-5)).toBe('-');
  });
});
