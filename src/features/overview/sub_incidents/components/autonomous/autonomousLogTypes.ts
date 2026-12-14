import type { AuditIncident } from '@/lib/bindings/AuditIncident';

export interface AutonomousLogProps {
  incidents: AuditIncident[];
  loading: boolean;
  /** The read failed: an empty list is then unknown, not "nothing handled". */
  failed?: boolean;
  onRetry?: () => void;
  onOpenIncident: (incident: AuditIncident) => void;
}

/**
 * What the continuation loop did with an incident it claimed, as the lane
 * reads it. The claim (`continuedAt`) is taken before any work, so only an
 * explicit `resumed` outcome counts as handled:
 * - `resumed`: the blocked work was re-run.
 * - `needs_human`: the loop refused (no task context, a simulation) or failed.
 * - `moot`: nothing was left to continue (the work or its agent is gone).
 * - `unrecorded`: claimed before outcomes were recorded, or the write failed.
 */
export type ContinuationState = 'resumed' | 'needs_human' | 'moot' | 'unrecorded';

export function continuationState(incident: AuditIncident): ContinuationState {
  switch (incident.continuationOutcome) {
    case 'resumed': return 'resumed';
    case 'refused':
    case 'failed': return 'needs_human';
    case 'moot': return 'moot';
    default: return 'unrecorded';
  }
}

/** The lane's KPI: incidents whose blocked work was actually re-run. */
export function countResumed(incidents: AuditIncident[]): number {
  return incidents.filter((i) => continuationState(i) === 'resumed').length;
}

/**
 * How long an incident sat between being raised and the system resuming it,
 * as a short human label. Null when it was not resumed (or the stamps are
 * unusable) — the caller renders nothing rather than a fabricated zero. A
 * claim with no recorded `resumed` outcome is not a resumption.
 */
export function resumeLatencyLabel(incident: AuditIncident): string | null {
  if (!incident.continuedAt || continuationState(incident) !== 'resumed') return null;
  const ms = Date.parse(incident.continuedAt) - Date.parse(incident.createdAt);
  if (!Number.isFinite(ms) || ms < 0) return null;
  const mins = Math.round(ms / 60000);
  if (mins < 1) return '<1m';
  if (mins < 60) return `${mins}m`;
  const hours = Math.round(mins / 60);
  return hours < 24 ? `${hours}h` : `${Math.round(hours / 24)}d`;
}
