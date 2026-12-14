// The autonomous log — "Register" (won the 2026-08-26 round-2 A/B over
// Timeline / Receipts and the round-1 Trail).
//
// Strategy: a STRICT register with a loud left-hand latency column. Every row
// is one line; the first column is the resume latency as a big green
// tabular numeral (the metric this log exists to show) for a RESUMED incident,
// or what the continuation did instead (needs you / nothing to resume / not
// recorded): the claim alone is not a resumption. Then the source
// glyph tile, then the title at body weight given the whole remaining width,
// then agent in bold. The Raised / Resumed clocks were dropped at
// consolidation — the latency numeral already states their difference, and
// the width buys the title room it was losing to truncation. Header cells
// align over the same grid so columns scan top-to-bottom.

import { PressSurface } from '@/features/shared/components/buttons/PressSurface';
import { ArrowUpRight, PlayCircle, ShieldCheck } from 'lucide-react';
import Button from '@/features/shared/components/buttons/Button';
import { openExecutionFromLink } from '@/lib/deepLinks/navigationLinks';
import { Tooltip } from '@/features/shared/components/display/Tooltip';
import { useTranslation } from '@/i18n/useTranslation';
import { AthenaComposedBadge } from '@/features/shared/components/feedback/AthenaComposedBadge';
import { severityBadgeClass, sourceTableIcon, sourceTableLabel } from '../../libs/incidentTaxonomy';
import { continuationState, type AutonomousLogProps } from './autonomousLogTypes';
import { AutonomousLogFrame, ContinuationOutcomeCell } from './autonomousLogShared';

const GRID = '128px 32px minmax(280px, 3fr) minmax(120px, 1fr) 28px';

export function AutonomousLogRegister(props: AutonomousLogProps) {
  const { t } = useTranslation();
  const l = t.overview.incidents.ledger;
  const H = ({ children, right }: { children: React.ReactNode; right?: boolean }) => (
    <span className={`typo-eyebrow text-ink-2 ${right ? 'text-right' : ''}`}>{children}</span>
  );
  return (
    <AutonomousLogFrame
      {...props}
      dense
      rowHeight={40}
      header={
        <>
          <div className="flex items-center gap-2 px-4 py-2.5 border-b border-hair">
            <ShieldCheck className="h-4 w-4 text-status-success" aria-hidden="true" />
            <h3 className="typo-heading text-foreground">{t.overview.incidents.noc_handled_title}</h3>
            <AthenaComposedBadge variant="handled" label={t.overview.incidents.noc_handled_by} />
          </div>
          <div className="sticky top-0 z-10 grid items-center gap-3 border-b border-hair bg-background/95 px-4 py-1.5" style={{ gridTemplateColumns: GRID }} role="row">
            <H right>{l.col_outcome}</H><span /><H>{t.overview.incidents.col_incident}</H><H>{t.overview.incidents.filter_persona_label}</H><span />
          </div>
        </>
      }
      renderRow={(inc, index) => {
        const SourceIcon = sourceTableIcon(inc.sourceTable);
        const runId = continuationState(inc) === 'resumed' ? inc.continuationExecutionId : null;
        // The row opens the incident; the trailing control opens the continuation
        // run. Two press targets side by side, never one nested in the other.
        return (
          <div style={{ gridTemplateColumns: GRID }}
            className={`group grid w-full items-center gap-3 border-b border-b-primary/[0.06] px-4   hover:bg-secondary/25  ${index % 2 === 1 ? 'bg-primary/[0.02]' : ''}`}>
            <PressSurface onPress={() => props.onOpenIncident(inc)} aria-label={l.open_incident}
              className="col-span-4 grid grid-cols-subgrid items-center gap-3 py-2">
              <ContinuationOutcomeCell incident={inc} />
              <Tooltip content={sourceTableLabel(t, inc.sourceTable)}><span className={`flex h-7 w-7 items-center justify-center rounded-card border ${severityBadgeClass(inc.severity)}`}>
                <SourceIcon className="h-3.5 w-3.5" />
              </span></Tooltip>
              <Tooltip content={inc.title}><span className="truncate typo-body text-foreground">{inc.title}</span></Tooltip>
              <span className="truncate typo-body text-foreground">{inc.personaName ?? '—'}</span>
            </PressSurface>
            {runId ? (
              <Tooltip content={l.open_continuation_run}>
                <Button variant="ghost" size="icon-xs" aria-label={l.open_continuation_run} className="justify-self-end"
                  onClick={() => { openExecutionFromLink(runId); }} icon={<PlayCircle className="h-3.5 w-3.5" aria-hidden="true" />} />
              </Tooltip>
            ) : (
              <ArrowUpRight className="h-3.5 w-3.5 justify-self-end text-ink-3 transition-colors group-hover:text-primary" aria-hidden="true" />
            )}
          </div>
        );
      }}
    />
  );
}
