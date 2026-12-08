import { describe, expect, it } from 'vitest';
import type { AuditIncident } from '@/lib/bindings/AuditIncident';
import { continuationState, countResumed, resumeLatencyLabel } from '../autonomousLogTypes';

function incident(over: Partial<AuditIncident>): AuditIncident {
  return {
    id: 'i1', sourceTable: 'persona_blocker', sourceId: 'e1', dedupKey: 'persona_blocker:e1',
    personaId: 'p1', personaName: 'Agent', executionId: null, severity: 'high', kind: 'blocked_dependency',
    title: 'Needs the key', detail: null, status: 'resolved', acknowledgedAt: null, acknowledgedBy: null,
    resolvedAt: '2026-12-08T10:00:00.000Z', resolutionNote: null,
    continuedAt: '2026-12-08T10:05:00.000Z', continuationOutcome: null, continuationExecutionId: null,
    createdAt: '2026-12-08T10:00:00.000Z',
    ...over,
  };
}

describe('the autonomous lane reads the recorded outcome, not the claim', () => {
  it('maps every outcome token, and a claim without one to "unrecorded"', () => {
    expect(continuationState(incident({ continuationOutcome: 'resumed' }))).toBe('resumed');
    expect(continuationState(incident({ continuationOutcome: 'refused' }))).toBe('needs_human');
    expect(continuationState(incident({ continuationOutcome: 'failed' }))).toBe('needs_human');
    expect(continuationState(incident({ continuationOutcome: 'moot' }))).toBe('moot');
    expect(continuationState(incident({ continuationOutcome: null }))).toBe('unrecorded');
  });

  it('shows a resume latency only for a resumed incident', () => {
    expect(resumeLatencyLabel(incident({ continuationOutcome: 'resumed' }))).toBe('5m');
    expect(resumeLatencyLabel(incident({ continuationOutcome: null }))).toBeNull();
    expect(resumeLatencyLabel(incident({ continuationOutcome: 'refused' }))).toBeNull();
  });

  it('counts resumed incidents only for the KPI', () => {
    const rows = [
      incident({ id: 'a', continuationOutcome: 'resumed' }),
      incident({ id: 'b', continuationOutcome: 'refused' }),
      incident({ id: 'c', continuationOutcome: null }),
      incident({ id: 'd', continuationOutcome: 'moot' }),
    ];
    expect(countResumed(rows)).toBe(1);
  });
});
