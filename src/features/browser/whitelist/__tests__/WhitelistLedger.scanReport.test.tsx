/**
 * The scan's report was stored and rendered nowhere: Confirm agreed to a survey
 * nobody could read, a failed row said Failed with no why, and a probe looked
 * identical to a model scan. The ledger now opens the report under the table.
 */
import { describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen, within } from '@testing-library/react';

import WhitelistLedger from '../WhitelistLedger';
import type { BrowserSite, BrowserSiteScan } from '../../types';

const REPORT: BrowserSiteScan = {
  transport: 'webmcp-polyfill',
  pageTools: [
    { name: 'search_orders', description: 'Find orders', reversible: true, sideEffects: 'none', class: 'auto' },
    { name: 'refund_order', description: 'Refund an order', reversible: false, sideEffects: 'external', class: 'gated' },
  ],
  operableCount: 42,
  landmarks: ['main'],
  forms: [],
  loginForm: { userRef: 'e1', passRef: 'e2', submitRef: 'e3' },
  blockers: [],
  tier: 2,
  notes: 'ok',
};

function site(over: Partial<BrowserSite>): BrowserSite {
  return {
    origin: 'https://app.example.com', label: 'App', enabled: true, overrides: {}, budget: 50,
    credentialId: null, scanStatus: 'proposed', scanTier: 2, scanReport: REPORT, scanAt: null,
    firstSeen: 0, lastSeen: 0, createdBy: 'operator', ...over,
  };
}

function renderLedger(sites: BrowserSite[]) {
  const noop = vi.fn().mockResolvedValue(undefined);
  render(
    <WhitelistLedger sites={sites} loading={false} onToggle={noop} onScan={noop} onConfirm={noop}
      onRemove={noop} onOpen={noop} onEdit={vi.fn()} />,
  );
}

async function openReport(origin: string) {
  fireEvent.click(await screen.findByTestId(`whitelist-report-${origin}`));
  return screen.findByTestId(`scan-report-${origin}`);
}

describe('WhitelistLedger scan report', () => {
  it('shows a proposed row its findings before Confirm, page tools with their class', async () => {
    renderLedger([site({})]);
    const panel = await openReport('https://app.example.com');
    expect(within(panel).getByText('42')).toBeTruthy();
    const tools = within(panel).getByTestId('scan-report-tools');
    expect(within(tools).getByText('search_orders')).toBeTruthy();
    expect(within(tools).getByText('refund_order')).toBeTruthy();
    expect(within(panel).getByText('ok')).toBeTruthy();
    expect(within(panel).queryByTestId('scan-report-probe')).toBeNull();
  });

  it('shows a failed row its reason, and no findings from the empty report', async () => {
    renderLedger([site({
      scanStatus: 'failed', scanTier: 0,
      scanReport: { ...REPORT, pageTools: [], operableCount: 0, loginForm: null, transport: 'none', tier: 0, notes: 'the scan did not finish within 600s' },
    })]);
    const panel = await openReport('https://app.example.com');
    expect(within(panel).getByTestId('scan-report-failure').textContent).toContain('the scan did not finish within 600s');
    expect(within(panel).queryByTestId('scan-report-tools')).toBeNull();
  });

  it('labels a probe-only report as a probe, also when a failed rescan kept it', async () => {
    renderLedger([site({
      scanStatus: 'failed',
      scanReport: { ...REPORT, notes: 'rescan failed: the local bridge server is not up | kept from the previous scan: probe-only: no CLI' },
    })]);
    const panel = await openReport('https://app.example.com');
    expect(within(panel).getByTestId('scan-report-probe')).toBeTruthy();
    expect(within(panel).getByTestId('scan-report-failure').textContent).toContain('the local bridge server is not up');
    // The kept findings are still there.
    expect(within(panel).getByTestId('scan-report-tools')).toBeTruthy();
  });

  it('offers nothing new for a row never scanned or still scanning', async () => {
    renderLedger([
      site({ origin: 'https://a.example.com', scanStatus: 'none', scanReport: null, scanTier: null }),
      site({ origin: 'https://b.example.com', scanStatus: 'running' }),
    ]);
    await screen.findByTestId('whitelist-row-https://a.example.com');
    expect(screen.queryByTestId('whitelist-report-https://a.example.com')).toBeNull();
    expect(screen.queryByTestId('whitelist-report-https://b.example.com')).toBeNull();
  });

  it('renders model text as text, never as markup', async () => {
    renderLedger([site({ scanReport: { ...REPORT, notes: '<img src=x onerror=alert(1)>' } })]);
    const panel = await openReport('https://app.example.com');
    expect(panel.querySelector('img')).toBeNull();
    expect(within(panel).getByText('<img src=x onerror=alert(1)>')).toBeTruthy();
  });
});
