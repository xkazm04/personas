import { describe, it, expect, vi } from 'vitest';
import { render, screen } from '@testing-library/react';

// Smoke 2026-12-11: Teams > Projects crashed into its error boundary because the
// full `shared` English section had not landed (only its 11 first-paint keys
// had), so `t.shared.sort_by` was undefined and ColumnHeader called `.replace`
// on it. A header must degrade while its section loads, never throw.
vi.mock('@/i18n/useTranslation', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/i18n/useTranslation')>();
  return {
    ...actual,
    useTranslation: () => {
      const real = actual.useTranslation();
      return { ...real, t: { ...real.t, shared: {} } };
    },
  };
});

import { UnifiedTable, type TableColumn } from '../UnifiedTable';

interface Row { id: string; name: string }

describe('UnifiedTable header while the shared section is still loading', () => {
  it('renders sortable, filterable and searchable headers without throwing', () => {
    const columns: TableColumn<Row>[] = [{
      key: 'name', label: 'Name', width: '1fr', sortable: true, render: (r) => r.name,
      searchable: true, searchValue: '', onSearchChange: vi.fn(),
      filterOptions: [{ value: 'x', label: 'X' }], filterValue: '', onFilterChange: vi.fn(),
    }];
    render(
      <UnifiedTable<Row>
        columns={columns}
        data={[{ id: 'a', name: 'Alpha' }]}
        getRowKey={(r) => r.id}
        rowHeight={40}
        defaultSortKey="name"
        defaultSortDir="asc"
      />,
    );
    expect(screen.getByText('Alpha')).toBeTruthy();
  });
});
