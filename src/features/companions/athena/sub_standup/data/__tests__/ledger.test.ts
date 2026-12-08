import { describe, expect, it } from 'vitest';

import type { StandupEvent } from '@/lib/bindings/StandupEvent';
import { ledgerIds, mergeLedgers } from '../useStandupLive';

const ev = (id: string, standupId: string, at: number): StandupEvent => ({
  id, standupId, at, kind: 'sweep', summary: id,
});

describe('the away log of a revision', () => {
  it('an armed revision reads its own ledger; a draft or ended amendment reads its parent too', () => {
    expect(ledgerIds(null)).toEqual([]);
    expect(ledgerIds({ id: 'r1', status: 'armed', parentId: undefined })).toEqual(['r1']);
    expect(ledgerIds({ id: 'r2', status: 'armed', parentId: 'r1' })).toEqual(['r2']);
    expect(ledgerIds({ id: 'r2', status: 'draft', parentId: 'r1' })).toEqual(['r2', 'r1']);
    expect(ledgerIds({ id: 'r2', status: 'ended', parentId: 'r1' })).toEqual(['r2', 'r1']);
    expect(ledgerIds({ id: 'r1', status: 'draft', parentId: undefined })).toEqual(['r1']);
  });

  it('merges the ledgers newest first and keeps the limit', () => {
    const merged = mergeLedgers([[ev('a', 'r2', 5)], [ev('c', 'r1', 9), ev('b', 'r1', 5), ev('z', 'r1', 1)]], 3);
    expect(merged.map((e) => e.id)).toEqual(['c', 'b', 'a']);
  });
});
