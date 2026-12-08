import { describe, it, expect, vi } from 'vitest';
import { useState } from 'react';
import { render, screen, waitFor } from '@testing-library/react';
import type { IntrospectedTable } from '@/hooks/database/useTableIntrospection';

// The "N+ tables" / capped strings are added to en.json by the Director; until
// then give the footer real templates so its wording is observable.
vi.mock('@/i18n/useTranslation', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/i18n/useTranslation')>();
  return {
    ...actual,
    useTranslation: () => {
      const real = actual.useTranslation();
      const databases = {
        ...real.t.vault.databases,
        table_count_more: '{count}+ tables',
        key_count_more: '{count}+ keys',
        database_count_more: '{count}+ databases',
        filter_drain_capped: 'Searched the first {count} tables only',
      };
      return { ...real, t: { ...real.t, vault: { ...real.t.vault, databases } } };
    },
  };
});

// jsdom has no layout, so the scroll-driven loader would see a zero-height list
// as "end reached" and load on its own. Isolate the filter drain from it.
vi.mock('@/hooks/utility/interaction/useEndReached', () => ({ useEndReached: () => {} }));

import { TableListSidebar } from '../TableListSidebar';

const page = (from: number, n: number, name = (i: number) => `table_${i}`): IntrospectedTable[] =>
  Array.from({ length: n }, (_, i) => ({ table_name: name(from + i), table_type: 'TABLE' }));

const noop = () => {};

/** Two pages of 50; the only `orders` table sits on page 2. */
function Harness({ onLoadMoreSpy, filter, pages }: { onLoadMoreSpy: () => void; filter: string; pages: IntrospectedTable[][] }) {
  const [loaded, setLoaded] = useState(1);
  const tables = pages.slice(0, loaded).flat();
  const truncated = loaded < pages.length;
  return (
    <TableListSidebar
      tables={tables}
      redisKeys={[]}
      loading={false}
      error={null}
      isRedis={false}
      filter={filter}
      onFilterChange={noop}
      selectedTable={null}
      selectedKey={null}
      pinnedTableNames={new Set()}
      onSelectTable={noop}
      onSelectKey={noop}
      onRefresh={noop}
      onContextMenu={noop}
      credentialId="cred-1"
      truncated={truncated}
      onLoadMore={() => {
        onLoadMoreSpy();
        setTimeout(() => setLoaded((n) => n + 1), 5);
      }}
    />
  );
}

describe('TableListSidebar filter searches beyond the loaded page', () => {
  it('a match on page 2 appears after typing a filter, never "no matching tables" first', async () => {
    const spy = vi.fn();
    const pages = [page(0, 50), [...page(50, 49), { table_name: 'orders', table_type: 'TABLE' }]];
    render(<Harness onLoadMoreSpy={spy} filter="orders" pages={pages} />);
    expect(screen.queryByText('No matching tables')).toBeNull();
    await waitFor(() => expect(screen.getByText('orders')).toBeTruthy());
    expect(spy).toHaveBeenCalledTimes(1);
  });

  it('without a filter nothing is drained', () => {
    const spy = vi.fn();
    render(<Harness onLoadMoreSpy={spy} filter="" pages={[page(0, 50), page(50, 50)]} />);
    expect(spy).not.toHaveBeenCalled();
  });

  it('while more pages exist the footer never states the loaded count as the total', () => {
    render(<Harness onLoadMoreSpy={noop} filter="" pages={[page(0, 50), page(50, 50)]} />);
    const footer = screen.getByTestId('db-table-list-count');
    expect(footer.textContent).toContain('50+ tables');
  });

  it('the drain is bounded and says so when the cap is hit', async () => {
    const spy = vi.fn();
    const pages = Array.from({ length: 30 }, (_, p) => page(p * 50, 50));
    render(<Harness onLoadMoreSpy={spy} filter="no-such-table" pages={pages} />);
    await waitFor(() => expect(screen.getByTestId('db-table-list-drain-capped')).toBeTruthy(), { timeout: 3000 });
    expect(spy).toHaveBeenCalledTimes(20);
    expect(screen.getByText('No matching tables')).toBeTruthy();
  });
});
