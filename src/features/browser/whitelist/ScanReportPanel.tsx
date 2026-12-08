/**
 * The site scan's report, under the whitelist ledger: what the scan found and
 * therefore what Confirm agrees to (the server classes each page tool from the
 * CONFIRMED scan's tool list), why a failed scan failed, and whether the
 * report is a probe rather than a model scan.
 *
 * Every string the scan stored came from a model reading an untrusted page, or
 * from the scan command's own notes: it renders as plain text, never as markup
 * and never as a heading.
 */
import { X } from 'lucide-react';

import Button from '@/features/shared/components/buttons/Button';
import { KeyValueGrid, Section } from '@/features/shared/components/kit';
import { useTranslation } from '@/i18n/useTranslation';

import type { BrowserSite, BrowserSiteScan } from '../types';

/** How the scan command starts the notes of a failed RESCAN, and how it appends
 *  the previous scan's notes it kept (src-tauri/src/commands/browser/sites.rs;
 *  __tests__/scanReportNotes.test.ts reads both out of that file). */
export const RESCAN_FAILED_PREFIX = 'rescan failed: ';
export const RESCAN_KEPT_SEPARATOR = ' | kept from the previous scan: ';
/** The no-CLI fallback's notes (`probe_only_scan` in the same file). */
export const PROBE_ONLY_NOTE = 'probe-only';

export interface ScanNotes {
  /** Why the scan failed, when the row is failed (or a rescan failed). */
  failure: string | null;
  /** The report's own notes, with any failure prefix removed. */
  notes: string;
  /** The report was a deterministic probe, not a model scan. */
  probeOnly: boolean;
  /** A failed rescan kept the previous report: its fields are still shown. */
  keptPrevious: boolean;
}

/** Split stored notes defensively: an unknown shape is shown whole as notes. */
export function parseScanNotes(status: BrowserSite['scanStatus'], raw: string): ScanNotes {
  const text = raw.trim();
  if (text.startsWith(RESCAN_FAILED_PREFIX)) {
    const rest = text.slice(RESCAN_FAILED_PREFIX.length);
    const at = rest.indexOf(RESCAN_KEPT_SEPARATOR);
    const failure = (at < 0 ? rest : rest.slice(0, at)).trim() || null;
    const notes = at < 0 ? '' : rest.slice(at + RESCAN_KEPT_SEPARATOR.length).trim();
    return { failure, notes, probeOnly: notes.startsWith(PROBE_ONLY_NOTE), keptPrevious: true };
  }
  if (status === 'failed') {
    // A first scan (or one interrupted at boot) files an empty report whose
    // notes are the reason: there are no findings to show beside it.
    return { failure: text || null, notes: '', probeOnly: false, keptPrevious: false };
  }
  return { failure: null, notes: text, probeOnly: text.startsWith(PROBE_ONLY_NOTE), keptPrevious: false };
}

/** A row has something to show: a report, and no scan running over it. */
export function hasScanReport(site: BrowserSite): site is BrowserSite & { scanReport: BrowserSiteScan } {
  return site.scanReport != null && site.scanStatus !== 'running' && site.scanStatus !== 'none';
}

export function ScanReportPanel({ site, onClose }: { site: BrowserSite & { scanReport: BrowserSiteScan }; onClose: () => void }) {
  const { t } = useTranslation();
  const w = t.browser.whitelist;
  const report = site.scanReport;
  const parsed = parseScanNotes(site.scanStatus, report.notes);
  const showFindings = site.scanStatus !== 'failed' || parsed.keptPrevious;
  const transport = { 'webmcp-native': w.report_transport_native, 'webmcp-polyfill': w.report_transport_polyfill, none: w.report_transport_none }[report.transport];
  const toolClass = { read: w.report_class_read, auto: w.report_class_auto, gated: w.report_class_gated };
  const blocker = { captcha: w.report_blocker_captcha, login_wall: w.report_blocker_login_wall, csp_frozen_globals: w.report_blocker_csp };

  return (
    <div data-testid={`scan-report-${site.origin}`} data-probe-only={parsed.probeOnly || undefined}>
      <Section
        level={2}
        title={w.report_title}
        meta={parsed.probeOnly ? <span data-testid="scan-report-probe">{w.report_probe_only}</span> : undefined}
        actions={<Button size="icon-sm" variant="ghost" onClick={onClose} aria-label={w.report_close}><X className="w-3.5 h-3.5" /></Button>}
      >
        {parsed.failure && (
          <div className="space-y-1" data-testid="scan-report-failure">
            <p className="typo-eyebrow text-status-error">{w.report_failed_reason}</p>
            <p className="typo-body text-ink-1 break-words">{parsed.failure}</p>
          </div>
        )}
        {showFindings && (
          <div className="space-y-3">
            {parsed.keptPrevious && <p className="typo-caption text-ink-2">{w.report_kept_previous}</p>}
            <KeyValueGrid
              min="10rem"
              items={[
                { k: w.report_transport, v: transport },
                { k: w.report_operable, v: <span className="num">{report.operableCount}</span> },
                { k: w.report_login_form, v: report.loginForm ? w.report_login_found : w.report_login_none },
                { k: w.report_blockers, v: report.blockers.length ? report.blockers.map((b) => blocker[b] ?? b).join(', ') : null, none: w.report_none },
                { k: w.report_notes, v: parsed.notes || null, none: w.report_none },
              ]}
            />
            <div className="space-y-1">
              <p className="typo-eyebrow text-ink-2">{w.report_page_tools}</p>
              {report.pageTools.length === 0 ? (
                <p className="typo-caption text-ink-2">{w.report_none}</p>
              ) : (
                <ul className="space-y-1" data-testid="scan-report-tools">
                  {report.pageTools.map((tool) => (
                    <li key={tool.name} className="flex items-baseline gap-2 typo-caption min-w-0">
                      <span className="typo-code text-ink-1 shrink-0">{tool.name}</span>
                      <span className="text-ink-1 shrink-0">{toolClass[tool.class] ?? tool.class}</span>
                      <span className="text-ink-2 truncate">{tool.description}</span>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          </div>
        )}
      </Section>
    </div>
  );
}
