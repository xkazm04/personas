/**
 * StandardsScanCard — Overview surface for the golden-standard scan (Stage 3b).
 *
 * Triggers `dev_tools_run_standards_scan`, listens for the
 * `dev_tools_standards_scan_status` event to know when it finishes, and renders
 * the per-rule compliance findings from `dev_standards`.
 */
import { useCallback, useEffect, useMemo, useState } from 'react';
import { AlertTriangle, ShieldCheck, ScanSearch, ListPlus } from 'lucide-react';
import { resolveError } from '@/lib/errors/errorRegistry';
import { useSystemStore } from '@/stores/systemStore';
import { useTranslation } from '@/i18n/useTranslation';
import { AsyncButton, Button } from '@/features/shared/components/buttons';
import { createTask, runStandardsScan } from '@/api/devTools/devTools';
import { toastCatch } from '@/lib/silentCatch';
import { StatusBadge } from '@/features/shared/components/display/StatusBadge';
import { useTypedTauriEvent } from '@/hooks/useTauriEvent';
import { EventName } from '@/lib/eventRegistry';

const STATUS_VARIANT: Record<string, 'success' | 'warning' | 'error' | 'neutral'> = {
  present: 'success',
  partial: 'warning',
  missing: 'error',
};
const STATUS_WEIGHT: Record<string, number> = { present: 1, partial: 0.5, missing: 0 };

export function StandardsScanCard({ projectId }: { projectId: string }) {
  const { t, tx } = useTranslation();
  const dp = t.plugins.dev_projects;
  const standards = useSystemStore((s) => s.standards);
  const fetchStandards = useSystemStore((s) => s.fetchStandards);
  const setPendingTaskFocusId = useSystemStore((s) => s.setPendingTaskFocusId);
  const setDevToolsTab = useSystemStore((s) => s.setDevToolsTab);
  const [scanning, setScanning] = useState(false);
  // Same action, same wording as the passport's monitoring console, so the
  // string is reused rather than re-translated into fourteen locales.
  const queueTaskLabel = t.plugins.dev_tools.monitoring_queue_task;

  // A failed obligation should leave a tracked item, not only a badge: a
  // `missing`/`partial` rule carries a recommendation, which is exactly the
  // body of a Run Desk task. Queueing jumps to the queue focused on the new
  // row, so the dispatch is visible where the work actually happens.
  const queueTask = async (title: string, recommendation: string | null) => {
    try {
      const task = await createTask(title, projectId, recommendation ?? undefined);
      setPendingTaskFocusId(task.id);
      setDevToolsTab('task-runner');
    } catch (err) {
      toastCatch('StandardsScanCard:queueTask')(err);
    }
  };

  useEffect(() => { void fetchStandards(projectId); }, [projectId, fetchStandards]);

  // A failed scan used to read exactly like a finished one: the spinner
  // stopped and the PREVIOUS rows and percentage repainted (the backend keeps
  // the old verdict on failure) with nothing saying the scan failed. The raw
  // backend message is held here (session-local) and resolved at render.
  const [scanFailure, setScanFailure] = useState<{ raw: string } | null>(null);
  useEffect(() => { setScanFailure(null); }, [projectId]);

  // Stop the spinner + refresh findings when the scan reports done.
  const onScanStatus = useCallback((payload: { project_id?: string; status?: string; error?: string | null }) => {
    if (payload?.project_id !== projectId) return;
    if (payload.status === 'complete' || payload.status === 'error') {
      setScanning(false);
      setScanFailure(payload.status === 'error' ? { raw: payload.error ?? '' } : null);
      void fetchStandards(projectId);
    }
  }, [projectId, fetchStandards]);
  useTypedTauriEvent(EventName.STANDARDS_SCAN_STATUS, onScanStatus, 'StandardsScanCard:listen');

  // The IPC is called directly: the store action swallows a failed start
  // (reportError, then resolves), so the card could not tell it apart from a
  // started scan and sat on "Scanning..." with the button disabled until the
  // tab remounted, waiting for a status event that would never come.
  const handleScan = async () => {
    setScanFailure(null);
    setScanning(true);
    try {
      await runStandardsScan(projectId);
    } catch (err) {
      setScanning(false);
      toastCatch('StandardsScanCard:runScan')(err);
    }
  };

  const compliancePct = useMemo(() => {
    if (standards.length === 0) return null;
    const sum = standards.reduce((acc, s) => acc + (STATUS_WEIGHT[s.status] ?? 0), 0);
    return Math.round((sum / standards.length) * 100);
  }, [standards]);

  return (
    <div className="mt-4 rounded-card border border-hair bg-surface-1">
      <div className="flex items-center gap-2 px-4 py-2.5 border-b border-hair">
        <ShieldCheck className="w-3.5 h-3.5 text-ink-2 flex-shrink-0" />
        <span className="typo-card-label">{dp.standards_scan_title}</span>
        {compliancePct !== null && (
          <span className="typo-caption text-foreground num">
            {compliancePct}% {dp.standards_compliance}
          </span>
        )}
        <Button
          variant="secondary"
          size="xs"
          className="ml-auto"
          icon={<ScanSearch className="w-3 h-3" />}
          loading={scanning}
          disabled={scanning}
          onClick={handleScan}
        >
          {scanning ? dp.standards_scan_running : dp.standards_scan_run}
        </Button>
      </div>

      {scanFailure && (
        <div role="alert" className="flex items-start gap-2 px-4 py-2.5 border-b border-hair" data-testid="standards-scan-failed">
          <AlertTriangle className="w-3.5 h-3.5 text-status-error flex-shrink-0 mt-0.5" />
          <span className="typo-caption text-foreground">
            {tx(dp.standards_scan_failed, { reason: resolveError(scanFailure.raw).message })}
            {standards.length > 0 && <> {dp.standards_scan_failed_previous}</>}
          </span>
        </div>
      )}

      {standards.length === 0 ? (
        // With a failure line above, "no scan yet" alone would be false: a scan ran and failed.
        !scanFailure && (
          <p className="px-4 py-4 typo-caption text-foreground text-center">
            {scanning ? dp.standards_scan_running : dp.standards_scan_empty}
          </p>
        )
      ) : (
        <ul className="divide-y divide-hair max-h-72 overflow-y-auto">
          {standards.map((s) => (
            <li key={s.id} className="flex items-center gap-2.5 px-4 py-2">
              <StatusBadge variant={STATUS_VARIANT[s.status] ?? 'neutral'} pill>{s.status}</StatusBadge>
              <span className="min-w-0 flex-1">
                <span className="typo-caption text-foreground truncate block">{s.title}</span>
                {s.recommendation && s.status !== 'present' && (
                  <span className="typo-caption text-foreground truncate block">{s.recommendation}</span>
                )}
              </span>
              <span className="typo-caption text-foreground shrink-0">{s.category}</span>
              {s.status !== 'present' && (
                <AsyncButton
                  variant="secondary"
                  size="xs"
                  className="shrink-0"
                  icon={<ListPlus className="w-3 h-3" />}
                  onClick={() => queueTask(s.title, s.recommendation)}
                >
                  {queueTaskLabel}
                </AsyncButton>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
