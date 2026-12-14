import { describe, expect, it } from 'vitest';
import { buildTurns, type TranscriptMessage } from './exchange';

const msg = (id: string, role: string, content: string, extra: Partial<TranscriptMessage> = {}): TranscriptMessage => ({
  id,
  role,
  content,
  createdAt: '2026-12-11T10:00:00Z',
  ...extra,
});

describe('buildTurns turn failure', () => {
  it('carries the backend failure state on the operator turn it belongs to', () => {
    const turns = buildTurns([
      msg('u1', 'user', 'first', { turnFailure: 'failed' }),
      msg('u2', 'user', 'second', { turnFailure: 'interrupted' }),
      msg('u3', 'user', 'third'),
      msg('a3', 'assistant', 'answer'),
    ]);
    expect(turns.map((t) => [t.ask?.content, t.failure])).toEqual([
      ['first', 'failed'],
      ['second', 'interrupted'],
      ['third', null],
    ]);
  });

  it('never marks a machine-opened turn as an operator failure', () => {
    const turns = buildTurns([msg('s1', 'system', '[proactive: idle_check]', { turnFailure: 'failed' })]);
    expect(turns[0]!.failure).toBeNull();
  });
});
