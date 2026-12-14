/**
 * The BYOM audit tab read its log once per mount, marked the tab fetched
 * before the read settled, and swallowed a failure, so a failed read (and the
 * wait before the first read returned) rendered "No audit entries yet" - an
 * operator checking the compliance trail was told there was none, for good.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor, act } from '@testing-library/react';
import type { ProviderAuditEntry } from '@/api/system/byom';

const listProviderAuditLog = vi.fn();
vi.mock('@/api/system/byom', () => ({
  getByomPolicy: vi.fn(async () => null),
  setByomPolicy: vi.fn(),
  deleteByomPolicy: vi.fn(),
  listProviderAuditLog: (...a: unknown[]) => listProviderAuditLog(...a),
  getProviderUsageStats: vi.fn(async () => []),
  getProviderUsageTimeseries: vi.fn(async () => []),
}));

import { useByomSettings, AUDIT_LOG_LIMIT } from '../libs/useByomSettings';
import { ByomAuditLog } from '../components/ByomAuditLog';
import { en } from '@/i18n/en';

/** Read where it is used, so it follows the catalog rather than freezing at import. */
const empty = () => en.settings.byom.audit_empty;

function entry(id: number): ProviderAuditEntry {
  // test fixture: only the fields the audit row renders
  return {
    id: `a${id}`, engine_kind: 'claude_code', model_used: 'm', routing_rule_name: null,
    compliance_rule_name: null, persona_name: `P${id}`, status: 'completed', cost_usd: null,
    duration_ms: null, was_failover: false,
  } as unknown as ProviderAuditEntry;
}

function Harness() {
  const bm = useByomSettings();
  return (
    <div>
      <button type="button" onClick={() => bm.setActiveSection('audit')}>to-audit</button>
      <button type="button" onClick={() => bm.setActiveSection('policy')}>to-policy</button>
      {bm.activeSection === 'audit' && (
        <ByomAuditLog auditLog={bm.auditLog} status={bm.auditStatus} limit={AUDIT_LOG_LIMIT} onRetry={bm.loadAuditLog} />
      )}
    </div>
  );
}

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

describe('BYOM audit log read', () => {
  beforeEach(() => listProviderAuditLog.mockReset());

  it('shows a failure with Retry, not the empty message, and Retry recovers', async () => {
    listProviderAuditLog.mockRejectedValueOnce(new Error('ipc down'));
    listProviderAuditLog.mockResolvedValueOnce([entry(1)]);
    render(<Harness />);
    fireEvent.click(screen.getByText('to-audit'));

    const retry = await screen.findByRole('button', { name: /retry/i });
    expect(screen.queryByText(empty())).toBeNull();

    fireEvent.click(retry);
    await waitFor(() => expect(screen.getByText('P1')).toBeTruthy());
    expect(listProviderAuditLog).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole('button', { name: /retry/i })).toBeNull();
  });

  it('ghosts under the header before the first read settles, never the empty message', async () => {
    const read = deferred<ProviderAuditEntry[]>();
    listProviderAuditLog.mockReturnValueOnce(read.promise);
    render(<Harness />);
    fireEvent.click(screen.getByText('to-audit'));

    expect(screen.getAllByRole('columnheader')).toHaveLength(8);
    expect(screen.getByRole('status')).toBeTruthy();
    expect(screen.queryByText(empty())).toBeNull();

    await act(async () => { read.resolve([]); await read.promise; });
    expect(screen.getByText(empty())).toBeTruthy();
  });

  it('reads again when the tab is re-entered after a failure', async () => {
    listProviderAuditLog.mockRejectedValueOnce(new Error('ipc down'));
    listProviderAuditLog.mockResolvedValueOnce([entry(2)]);
    render(<Harness />);
    fireEvent.click(screen.getByText('to-audit'));
    await screen.findByRole('button', { name: /retry/i });

    fireEvent.click(screen.getByText('to-policy'));
    fireEvent.click(screen.getByText('to-audit'));
    await waitFor(() => expect(screen.getByText('P2')).toBeTruthy());
    expect(listProviderAuditLog).toHaveBeenCalledTimes(2);
  });

  it('states the limit when a full page came back', async () => {
    listProviderAuditLog.mockResolvedValueOnce(Array.from({ length: AUDIT_LOG_LIMIT }, (_, i) => entry(i)));
    render(<Harness />);
    fireEvent.click(screen.getByText('to-audit'));
    await waitFor(() => expect(screen.getByTestId('byom-audit-limit')).toBeTruthy());
    expect(listProviderAuditLog).toHaveBeenCalledWith(AUDIT_LOG_LIMIT);
  });
});
