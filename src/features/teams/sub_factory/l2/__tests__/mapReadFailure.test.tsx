// A failed groups/contexts read on Factory L2 is not a never-scanned project.
// Before the fix the tab rendered "No contexts scanned yet" with a hint to run
// a Full scan (an expensive headless CLI run) against a repo that may already
// be mapped. Drives the REAL data hook into the REAL tab; only IPC and the
// tab's unrelated panels are mocked.
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { DevContext } from '@/lib/bindings/DevContext';

const listContexts = vi.fn();
const listContextGroups = vi.fn();

vi.mock('@/api/devTools/devTools', () => ({
  getProject: vi.fn().mockResolvedValue(null),
  listContextGroups: (...a: unknown[]) => listContextGroups(...a),
  listContexts: (...a: unknown[]) => listContexts(...a),
  listGoals: vi.fn().mockResolvedValue([]),
}));
vi.mock('@/api/devTools/kpis', () => ({
  listKpis: vi.fn().mockResolvedValue([]),
  updateKpi: vi.fn(),
}));
vi.mock('@/features/plugins/dev-tools/sub_context/useUseCases', () => ({
  useUseCases: () => ({ useCases: [], active: [], loading: false, scanning: false, scanLine: null, error: null, reload: () => {}, scan: async () => {}, cancelScan: async () => {} }),
}));
vi.mock('@/features/plugins/dev-tools/sub_context/useContextRuntime', () => ({
  useContextRuntime: () => ({ errorsByContext: new Map(), costByContext: new Map() }),
}));
vi.mock('../useFactoryScans', () => ({
  useFactoryScans: () => ({ kpiScanning: false, scanKpisNow: async () => {} }),
}));
vi.mock('../FactoryScanActions', () => ({ FactoryScanActions: () => null }));
vi.mock('../../foundry/CrewFoundryPanel', () => ({ CrewFoundryPanel: () => null }));

import { LOCAL } from '../../useFactoryWords';
import { useFactoryL2Data } from '../factoryL2Data';
import { FactoryOverviewTab } from '../FactoryOverviewTab';

/** The latest `reloadMap`, so a test can fire the reload a scan completion would. */
let reloadMap: () => void = () => {};
function Harness() {
  const data = useFactoryL2Data('p1');
  reloadMap = data.reloadMap;
  return <FactoryOverviewTab data={data} />;
}

// The tab reads id, name, group and the JSON file list from a context row.
const ctx = { id: 'c1', name: 'Billing', group_id: null, file_paths: '[]', business_feature: null, category: null } as unknown as DevContext;

beforeEach(() => {
  listContexts.mockReset();
  listContextGroups.mockReset();
  listContextGroups.mockResolvedValue([]);
});
afterEach(cleanup);

describe('Factory L2 map read failure', () => {
  it('renders an error with a retry, never the never-scanned empty state', async () => {
    listContexts.mockRejectedValueOnce(new Error('db locked'));
    render(<Harness />);
    await screen.findByTestId('factory-map-failed');
    expect(screen.queryByText(LOCAL.noContexts)).toBeNull();
    expect(screen.queryByText(LOCAL.noContextsHint)).toBeNull();

    // Retry re-runs the read and clears the error on success.
    listContexts.mockResolvedValueOnce([ctx]);
    fireEvent.click(screen.getAllByTestId('factory-map-retry')[0]!);
    await waitFor(() => expect(screen.queryByTestId('factory-map-failed')).toBeNull());
    expect(listContexts).toHaveBeenCalledTimes(2);
    expect(screen.getAllByText('Billing').length).toBeGreaterThan(0);
  });

  it('a failed RELOAD keeps the rows and still signals the failure', async () => {
    listContexts.mockResolvedValueOnce([ctx]);
    render(<Harness />);
    await waitFor(() => expect(screen.getAllByText('Billing').length).toBeGreaterThan(0));

    listContexts.mockRejectedValueOnce(new Error('db locked'));
    act(() => reloadMap());
    await screen.findByTestId('factory-map-stale');
    expect(screen.getAllByText('Billing').length).toBeGreaterThan(0);
    expect(screen.queryByText(LOCAL.noContexts)).toBeNull();
  });

  it('a genuinely empty project keeps the never-scanned empty state', async () => {
    listContexts.mockResolvedValueOnce([]);
    render(<Harness />);
    await screen.findByText(LOCAL.noContexts);
    expect(screen.queryByTestId('factory-map-failed')).toBeNull();
  });
});
