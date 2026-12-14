import { connectorCategoryTags } from '@/lib/credentials/builtinConnectors';
import { resolveProbeOutcome } from '@/lib/credentials/healthState';
import type { CredentialMetadata } from '@/lib/types/types';

/**
 * Re-exported from the generated binding rather than re-declared. The local
 * copy listed three tokens while the Rust enum has carried four since wave 9,
 * so `unreachable` — which the backend really does send — was unrepresentable
 * here and every consumer folded it into `failed`.
 */
export type { HealthProbeState } from '@/lib/bindings/HealthProbeState';
import type { HealthProbeState } from '@/lib/bindings/HealthProbeState';

export interface ConnectorTestResult {
  success: boolean;
  message: string;
  /**
   * Typed probe outcome from the backend. `unverifiable` means the
   * connector has no live probe at all (no HTTP healthcheck, no CLI verify, no
   * desktop-presence check), so the credential is stored but nothing was
   * actually checked — reporting it as a green "Ready" would be a claim we
   * cannot support. `unreachable` means the probe never got to ask at all
   * (connect / DNS / timeout) — also not a verdict about the credential. Null
   * on results predating the token; fall back to `success`.
   */
  state?: HealthProbeState | null;
  /** ISO timestamp of the test, when known. Only set for restored results. */
  testedAt?: string | null;
  /**
   * True when the result was restored from the credential's persisted
   * healthcheck rather than produced by a test in this session — the UI says
   * "last checked <when>" instead of implying it just ran.
   */
  cached?: boolean;
}

/**
 * How old a restored healthcheck may be before the row nudges for a re-test.
 * A day is long enough that a working setup isn't nagged every session, short
 * enough that "it worked yesterday" isn't treated as evidence about today.
 */
export const STALE_HEALTHCHECK_MS = 24 * 60 * 60 * 1000;

/**
 * True when a result was restored from persistence AND is old enough that it
 * should not be trusted as current. Live results from this session are never
 * stale — the user just watched them run.
 */
export function isStaleResult(result: ConnectorTestResult | null, now = Date.now()): boolean {
  if (!result?.cached || !result.testedAt) return false;
  const testedAt = Date.parse(result.testedAt);
  if (Number.isNaN(testedAt)) return false;
  return now - testedAt > STALE_HEALTHCHECK_MS;
}

export interface ConnectorStatus {
  name: string;
  credentialId: string | null;
  credentialName: string | null;
  testing: boolean;
  result: ConnectorTestResult | null;
  /**
   * The last real verdict, kept while `result` holds an `unreachable` attempt.
   * The attempt judged nothing, so it must not erase what the row last knew:
   * the verdict and the attempt are two facts. Readiness still reads `result`.
   */
  lastVerdict?: ConnectorTestResult | null;
  /** Transient error from the last credential link attempt. */
  linkError: string | null;
}

/**
 * Restore a connector's last known healthcheck from the credential record.
 *
 * Test outcomes used to live only in component state, so every visit to the
 * connectors surface opened blank and silently re-tested — even though the
 * backend had already persisted the answer on the credential. Returns null when
 * the credential has never been tested, which leaves the auto-test path free to
 * fire for genuinely unknown connectors.
 */
export function restoreHealthcheck(cred: CredentialMetadata | null | undefined): ConnectorTestResult | null {
  if (!cred || typeof cred.healthcheck_last_success !== 'boolean') return null;
  return {
    success: cred.healthcheck_last_success,
    message: cred.healthcheck_last_message ?? '',
    state: cred.healthcheck_last_state,
    testedAt: cred.healthcheck_last_tested_at,
    cached: true,
  };
}

// -- Connector readiness ----------------------------------------------
//
// Mirrors the run gate's `credential_is_usable` (connector_readiness.rs, which
// judges the credential the persona linked): execution needs a linked credential
// whose last healthcheck VERDICT did not fail. 'unhealthy' (an explicit probe
// failure) is refused outright until the credential passes a re-test or is
// re-linked. 'linked_untested', 'unverifiable' and 'healthy' pass. 'unreachable'
// carries no verdict -- the server keeps the previous one -- so it is not
// demoted here. The gate also refuses a credential edited since its last
// success; the status row carries no field for that, so this cannot see it.

export type ConnectorReadiness =
  | 'unlinked'        // no credential linked -- blocks execution
  | 'linked_untested' // credential linked, not yet tested
  | 'healthy'         // credential linked, healthcheck passed
  | 'unverifiable'    // credential linked, but the connector has no live probe
  | 'unreachable'     // credential linked, the probe could not reach the service
  | 'unhealthy';      // credential linked, healthcheck failed

export function deriveReadiness(status: ConnectorStatus): ConnectorReadiness {
  if (!status.credentialId) return 'unlinked';
  if (!status.result) return 'linked_untested';
  // The probe's typed outcome, resolved by the shared rule the vault uses
  // (`resolveProbeOutcome`), not by the `success` boolean.
  switch (resolveProbeOutcome(status.result)) {
    // `unverifiable` is NOT a failure: `credential_is_usable` only demotes an
    // explicit probe failure, so these still count as execution-ready. It is
    // separated from `healthy` purely so the UI stops claiming a green check
    // nothing earned.
    case 'unverifiable': return 'unverifiable';
    // `unreachable` (connect / DNS / timeout) arrives with success === false
    // but is no verdict on the credential (`HealthProbeState::is_verdict`):
    // the service was never asked. Folding it into `unhealthy` painted every
    // connector red on an offline laptop and taught the user that red is
    // noise; it gets its own state (and filter pill), never `unhealthy`.
    case 'unreachable': return 'unreachable';
    case 'verified': return 'healthy';
    case 'failed': return 'unhealthy';
  }
}

/** True when the last probe never reached the service, so it judged nothing. */
export function isUnreachable(result: ConnectorTestResult | null | undefined): boolean {
  return !!result && resolveProbeOutcome(result) === 'unreachable';
}

/**
 * True if the run gate would let this connector through: a linked credential
 * whose last healthcheck did not fail. A failed probe blocks the run.
 */
export function isExecutionReady(status: ConnectorStatus): boolean {
  const readiness = deriveReadiness(status);
  return readiness !== 'unlinked' && readiness !== 'unhealthy';
}

/**
 * Focusable health states. Mirrors the vault credential list's filter options
 * (healthy / unverifiable / failing / untested) and adds `stale`, which is
 * specific to this surface — the vault has no notion of a restored result
 * ageing out.
 */
export type ConnectorHealthFilter = ConnectorReadiness | 'stale';

/** Does a connector belong under the given health filter? */
export function matchesHealthFilter(status: ConnectorStatus, filter: ConnectorHealthFilter | null): boolean {
  if (!filter) return true;
  if (filter === 'stale') return isStaleResult(status.result);
  return deriveReadiness(status) === filter;
}

/**
 * A probe result read as a verdict: `pass` / `fail`, or null when there is no
 * verdict to compare (no result, or the probe never reached the service).
 */
function probeVerdict(result: ConnectorTestResult | null | undefined): 'pass' | 'fail' | null {
  if (!result) return null;
  const outcome = resolveProbeOutcome(result);
  if (outcome === 'unreachable') return null;
  return outcome === 'failed' ? 'fail' : 'pass';
}

export interface TestAllSummary {
  /** Failed before, passes now. */
  recovered: number;
  /** Passed before, fails now. */
  regressed: number;
  /** Fails now, and did not pass before (failed or never checked). */
  failing: number;
  /** The probe never reached the service: no verdict, reported on its own. */
  unreachable: number;
}

/**
 * Diff a Test-all batch against the results it replaced. Only verdicts count
 * on either side: an `unreachable` probe is neither a regression nor a
 * failure, and an `unreachable` baseline is not a failure a pass "recovers"
 * from. A null outcome (the test was already in flight) counts nowhere.
 */
export function summarizeTestAll(
  outcomes: readonly { name: string; result: ConnectorTestResult | null }[],
  baseline: ReadonlyMap<string, ConnectorTestResult | null>,
): TestAllSummary {
  const summary: TestAllSummary = { recovered: 0, regressed: 0, failing: 0, unreachable: 0 };
  for (const { name, result } of outcomes) {
    if (isUnreachable(result)) { summary.unreachable++; continue; }
    const now = probeVerdict(result);
    if (now === null) continue;
    const before = probeVerdict(baseline.get(name));
    if (now === 'pass') {
      if (before === 'fail') summary.recovered++;
    } else if (before === 'pass') {
      summary.regressed++;
    } else {
      summary.failing++;
    }
  }
  return summary;
}

/** True when the connector is stored but nothing could actually verify it. */
export function isUnverifiable(status: ConnectorStatus): boolean {
  return deriveReadiness(status) === 'unverifiable';
}

/**
 * Can this credential satisfy a connector slot named `connectorName`?
 *
 * Two paths, and BOTH are needed: a slot may name a concrete service
 * (`github`) or a category (`source_control`), because templates routinely
 * declare requirements at the category level. All 100 builtin connectors carry
 * at least one category tag — `github` alone answers to four (`source_control`,
 * `development`, `ci_cd`, `devops`) — so a strict `service_type === name` test
 * finds nothing at all for a category-shaped slot.
 *
 * `useConnectorStatuses` and `useUnfulfilledCredentials` already resolved both
 * paths; this is the same rule, named once, for the surfaces that only had the
 * strict half.
 */
export function credentialMatchesConnector(
  cred: Pick<CredentialMetadata, 'service_type'>,
  connectorName: string,
): boolean {
  return cred.service_type === connectorName
    || connectorCategoryTags(cred.service_type).includes(connectorName);
}

// -- UI status config -------------------------------------------------
//
// `labelKey` is the trailing segment of `t.agents.connectors.<labelKey>`.
// Consumers read the localized label via
// `t.agents.connectors[STATUS_CONFIG[key].labelKey]` rather than the raw
// English string. Keeps display labels in en.json (per the
// "Constants-with-labels" graduated rule from
// Patterns/explorer-preferences.md).

export const STATUS_CONFIG = {
  ready: { color: 'text-status-success', bg: 'bg-status-success/10 border-status-success/20', labelKey: 'status_ready' },
  untested: { color: 'text-status-info', bg: 'bg-status-info/10 border-status-info/20', labelKey: 'status_untested' },
  unverifiable: { color: 'text-ink-1', bg: 'bg-surface-2 border-hair', labelKey: 'status_unverifiable' },
  unreachable: { color: 'text-status-warning', bg: 'bg-status-warning/10 border-status-warning/20', labelKey: 'status_unreachable' },
  failed: { color: 'text-status-error', bg: 'bg-status-error/10 border-status-error/20', labelKey: 'status_failed' },
  missing: { color: 'text-status-warning', bg: 'bg-status-warning/10 border-status-warning/20', labelKey: 'status_missing' },
  testing: { color: 'text-status-info', bg: 'bg-status-info/10 border-status-info/20', labelKey: 'status_testing' },
} as const;

export function getStatusKey(status: ConnectorStatus): keyof typeof STATUS_CONFIG {
  if (status.testing) return 'testing';
  if (!status.credentialId) return 'missing';
  if (!status.result) return 'untested';
  switch (resolveProbeOutcome(status.result)) {
    case 'unverifiable': return 'unverifiable';
    case 'unreachable': return 'unreachable';
    case 'verified': return 'ready';
    case 'failed': return 'failed';
  }
}
