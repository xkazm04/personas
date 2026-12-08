import { memo, useRef } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import type { ProviderAuditEntry } from '@/api/system/byom';
import { ENGINE_LABELS } from '../libs/byomHelpers';
import { SectionHeading } from '@/features/shared/components/layout/SectionHeading';
import { useTranslation } from '@/i18n/useTranslation';
import { InlineErrorBanner } from '@/features/shared/components/feedback/InlineErrorBanner';
import type { AuditLogStatus } from '../libs/useByomSettings';

const ROW_HEIGHT = 44;
const VIRTUALIZE_THRESHOLD = 25;
const SCROLL_HEIGHT_PX = 480;

const STATUS_CLASSES: Record<string, string> = {
  completed: 'bg-status-success/15 text-status-success',
  failed: 'bg-status-error/15 text-status-error',
};
const STATUS_DEFAULT = 'bg-surface-2 text-foreground';

// Eight columns. The two rule columns sit between the model and the persona
// because they are the DECISION the row records - which routing rule picked
// this provider, and which compliance rule admitted it - and the log was
// auditing outcomes without them even though `provider_audit` has written both
// since the table existed.
const GRID_COLS =
  'minmax(0,2fr) minmax(0,1.8fr) minmax(0,1.6fr) minmax(0,1.6fr) minmax(0,2fr) minmax(0,1.3fr) minmax(0,1fr) minmax(0,1fr)';

/**
 * A rule name, or a mark that no rule is recorded. NEVER a word like "default":
 * `routing_rule_name` is null when the audit writer recorded no rule, which is
 * not the same claim as "the default rule fired", and an auditor cannot tell
 * the two apart once the log has invented one.
 */
function ruleName(value: string | null): string {
  return value != null && value.trim() !== '' ? value : '-';
}

function statusClass(status: string): string {
  return STATUS_CLASSES[status] ?? STATUS_DEFAULT;
}

function formatCost(value: number | null): string {
  return value != null ? `$${value.toFixed(4)}` : '-';
}

function formatDuration(ms: number | bigint | null): string {
  return ms != null ? `${Math.round(Number(ms) / 1000)}s` : '-';
}

interface AuditRowProps {
  entry: ProviderAuditEntry;
  failoverLabel: string;
  style?: React.CSSProperties;
}

const AuditRow = memo(function AuditRow({ entry, failoverLabel, style }: AuditRowProps) {
  return (
    <div
      role="row"
      className="grid items-center border-b border-hair hover:bg-surface-1"
      style={{ ...style, gridTemplateColumns: GRID_COLS }}
    >
      <div role="cell" className="p-2.5 min-w-0 flex items-center gap-1.5">
        <span className="text-foreground truncate">
          {ENGINE_LABELS[entry.engine_kind] || entry.engine_kind}
        </span>
        {entry.was_failover && (
          <span className="typo-caption shrink-0 px-1.5 py-0.5 text-status-warning">
            {failoverLabel}
          </span>
        )}
      </div>
      <div role="cell" className="p-2.5 text-foreground truncate">{entry.model_used || '-'}</div>
      <div
        role="cell"
        data-testid="byom-audit-routing-rule"
        className="p-2.5 text-foreground truncate"
      >
        {ruleName(entry.routing_rule_name)}
      </div>
      <div
        role="cell"
        data-testid="byom-audit-compliance-rule"
        className="p-2.5 text-foreground truncate"
      >
        {ruleName(entry.compliance_rule_name)}
      </div>
      <div role="cell" className="p-2.5 text-foreground truncate">{entry.persona_name}</div>
      <div role="cell" className="p-2.5 min-w-0">
        <span className={`typo-caption px-1.5 py-0.5 rounded-full ${statusClass(entry.status)}`}>
          {entry.status}
        </span>
      </div>
      <div role="cell" className="p-2.5 text-right text-foreground">{formatCost(entry.cost_usd)}</div>
      <div role="cell" className="p-2.5 text-right text-foreground">{formatDuration(entry.duration_ms)}</div>
    </div>
  );
});

/** Ghost rows at the real row height, under the real header (loading pattern v2). */
function AuditGhostRows({ label }: { label: string }) {
  return (
    <div role="status" aria-label={label}>
      {[0, 1, 2].map((i) => (
        <div key={i} aria-hidden="true" className="flex items-center border-b border-hair px-2.5" style={{ height: ROW_HEIGHT }}>
          <div className="h-3 w-full rounded-interactive bg-primary/[0.06] animate-fade-in" style={{ animationDelay: `${120 + i * 35}ms` }} />
        </div>
      ))}
    </div>
  );
}

interface ByomAuditLogProps {
  auditLog: ProviderAuditEntry[];
  /** Where the read stands; a failed read is never rendered as "no entries". */
  status: AuditLogStatus;
  /** The row limit the read asked for; a full page says so. */
  limit: number;
  onRetry: () => void;
}

export function ByomAuditLog({ auditLog, status, limit, onRetry }: ByomAuditLogProps) {
  const { t, tx } = useTranslation();
  const s = t.settings.byom;
  const failoverLabel = s.failover;
  const hasRows = auditLog.length > 0;
  const ghost = !hasRows && (status === 'idle' || status === 'loading');

  const scrollRef = useRef<HTMLDivElement>(null);
  const shouldVirtualize = auditLog.length > VIRTUALIZE_THRESHOLD;

  const virtualizer = useVirtualizer({
    count: auditLog.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 8,
    enabled: shouldVirtualize,
  });

  const virtualItems = virtualizer.getVirtualItems();
  const totalSize = virtualizer.getTotalSize();

  return (
    <div className="space-y-4">
      <div className="rounded-modal border border-hair bg-card-bg p-4 space-y-3">
        <SectionHeading title={s.audit_title} />
        <p className="typo-body text-foreground">
          {s.audit_hint}
        </p>

        {status === 'failed' && (
          <InlineErrorBanner severity="error" compact message={s.audit_load_failed} onRetry={onRetry} />
        )}
        {status === 'ready' && auditLog.length >= limit && (
          <p data-testid="byom-audit-limit" className="typo-body text-ink-2">
            {tx(s.audit_latest_count, { count: limit })}
          </p>
        )}
        {status === 'ready' && !hasRows ? (
          <p className="typo-body text-foreground text-center py-6">
            {s.audit_empty}
          </p>
        ) : !hasRows && !ghost ? null : (
          <div role="table" className="border border-hair rounded-card overflow-hidden typo-body">
            <div role="row" className="grid border-b border-hair bg-surface-1" style={{ gridTemplateColumns: GRID_COLS }}>
              {[s.audit_provider, s.audit_model, s.audit_routing_rule, s.audit_compliance_rule,
                s.audit_persona, s.audit_status, s.audit_cost, s.audit_time].map((label, i) => (
                <div key={i} role="columnheader" className={`${i >= 6 ? 'text-right' : 'text-left'} p-2.5 text-foreground`}>{label}</div>
              ))}
            </div>
            <div
              ref={scrollRef}
              role="rowgroup"
              className="overflow-y-auto"
              style={shouldVirtualize ? { maxHeight: `${SCROLL_HEIGHT_PX}px` } : undefined}
            >
              {ghost ? (
                <AuditGhostRows label={s.audit_loading} />
              ) : shouldVirtualize ? (
                <div style={{ height: `${totalSize}px`, position: 'relative' }}>
                  {virtualItems.map((virtualRow) => {
                    const entry = auditLog[virtualRow.index]!;
                    const style = { position: 'absolute', top: 0, left: 0, width: '100%', height: `${virtualRow.size}px`, transform: `translateY(${virtualRow.start}px)` } as const;
                    return <AuditRow key={entry.id} entry={entry} failoverLabel={failoverLabel} style={style} />;
                  })}
                </div>
              ) : (
                auditLog.map((entry) => <AuditRow key={entry.id} entry={entry} failoverLabel={failoverLabel} />)
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
