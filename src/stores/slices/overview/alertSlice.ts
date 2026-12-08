import type { StateCreator } from "zustand";
import type { OverviewStore } from "../../storeTypes";
import type { AlertRule } from "@/lib/bindings/AlertRule";
import type { FiredAlert } from "@/lib/bindings/FiredAlert";
import type { AlertMetric } from "@/lib/bindings/AlertMetric";
import type { AlertSeverity } from "@/lib/bindings/AlertSeverity";
import * as api from "@/api/overview/observability";
import { extractMessage, silentCatch, toastCatch } from "@/lib/silentCatch";
import { en } from "@/i18n/en";
import type { Translations } from "@/i18n/generated/types";

// -- Alert metric / severity display helpers (sourced from backend enums) -----

export type { AlertMetric } from "@/lib/bindings/AlertMetric";
export type { AlertOperator } from "@/lib/bindings/AlertOperator";
export type { AlertSeverity } from "@/lib/bindings/AlertSeverity";
export type { AlertRule } from "@/lib/bindings/AlertRule";
export type { FiredAlert } from "@/lib/bindings/FiredAlert";

/**
 * Key under the `alerts` section, not the English string.
 *
 * These option lists used to carry `label: en.alerts.metric_error_rate` — a
 * VALUE read from the English shim at MODULE SCOPE. Module init runs once,
 * before the user has picked a language and long before any locale chunk
 * resolves, so those labels were frozen English for every user in every locale.
 * The alert-rules panel rendered them directly with no `useTranslation()`
 * anywhere in the data path, so nothing could recover. `custom/no-module-scope-en-value`
 * now flags the pattern.
 *
 * Going through `Extract<keyof …>` rather than a bare string union means a key
 * renamed in en.json fails the build here instead of rendering blank at runtime.
 */
type AlertsSection = Translations['alerts'];
export type AlertLabelKey = Extract<
  keyof AlertsSection,
  | 'metric_error_rate'
  | 'metric_success_rate'
  | 'metric_cost'
  | 'metric_cost_spike'
  | 'metric_executions'
  | 'severity_info'
  | 'severity_warning'
  | 'severity_critical'
>;

/** Resolve an option label against a translation bundle (t from useTranslation). */
export function alertLabel(t: Translations, key: AlertLabelKey): string {
  return t.alerts[key];
}

export const ALERT_METRIC_OPTIONS: readonly { value: AlertMetric; labelKey: AlertLabelKey; unit: string }[] = [
  { value: 'error_rate', labelKey: 'metric_error_rate', unit: '%' },
  { value: 'success_rate', labelKey: 'metric_success_rate', unit: '%' },
  { value: 'cost', labelKey: 'metric_cost', unit: '$' },
  { value: 'cost_spike', labelKey: 'metric_cost_spike', unit: 'x' },
  { value: 'executions', labelKey: 'metric_executions', unit: '' },
];

export const ALERT_SEVERITY_OPTIONS: readonly { value: AlertSeverity; labelKey: AlertLabelKey; color: string }[] = [
  { value: 'info', labelKey: 'severity_info', color: '#3b82f6' },
  { value: 'warning', labelKey: 'severity_warning', color: '#f59e0b' },
  { value: 'critical', labelKey: 'severity_critical', color: '#ef4444' },
];

export const MAX_ALERT_HISTORY = 200;
/** Cap the in-memory active-toast queue. The container only ever shows 5; this
 *  just stops undismissed toasts accumulating without bound when alerts fire
 *  faster than the user clears them. */
export const MAX_ACTIVE_TOASTS = 20;

// -- Delivery (the client does not evaluate rules) ---------------------------
//
// ONE evaluator decides whether a rule fires: the Rust loop in
// src-tauri/src/commands/execution/alert_evaluator.rs (1-day summary window,
// scoped to the rule's persona, 1-hour cooldown against `fired_alerts`, opens
// the incident and runs auto-diagnosis, and runs with the UI closed). The client
// used to run a second evaluator over an 8-day fleet-wide window (and a third,
// over whatever range and persona the Observability tab showed); it ticked at
// mount, 30 s before the server's first pass, so on every launch it fired an
// alert against the wrong question and its row in `fired_alerts` muted the
// server's correct one for an hour. The client now only READS what the server
// fired and turns each newly seen row into a toast.

// -- Delivery health ---------------------------------------------------------

/**
 * Health of the client's alert DELIVERY pass (the last read of `fired_alerts`),
 * not of rule evaluation: the client no longer evaluates rules, so it no longer
 * reports rules evaluated or triggered. `lastError` is the failed read's cause.
 * Read by AlertRulesPanel's section meta (a dot and a relative time).
 */
export interface AlertEvalHealth {
  lastEvalAt: string | null;
  lastError: string | null;
}

// -- Slice -------------------------------------------------------------------

export interface AlertSlice {
  // State (fetched from backend)
  alertRules: AlertRule[];
  alertHistory: FiredAlert[];
  alertRulesLoading: boolean;
  alertHistoryLoading: boolean;
  alertRulesError: string | null;
  /** Non-null when the last history read failed. Read by AlertHistoryPanel and
   *  the Alerts card, so a failed read is not drawn as "All clear". */
  alertHistoryError: string | null;

  // TTL tracking for filter-independent fetches
  _alertRulesFetchedAt: number;
  _alertHistoryFetchedAt: number;

  // Ephemeral client-side state
  activeToasts: FiredAlert[];
  alertEvalHealth: AlertEvalHealth;
  /** Fired-alert ids already turned into a toast (or judged too old to). */
  _toastedAlertIds: Set<string>;
  /** Epoch ms this session began; alerts fired before it are history, not news. */
  _alertSessionStartedAt: number;

  // Backend CRUD (pass force=true to bypass TTL guard). A failed write toasts
  // once and REJECTS, so an awaiting caller can keep its form open.
  fetchAlertRules: (force?: boolean) => Promise<void>;
  fetchAlertHistory: (force?: boolean) => Promise<void>;
  addAlertRule: (rule: Omit<AlertRule, 'id' | 'created_at' | 'updated_at'>) => Promise<void>;
  updateAlertRule: (id: string, updates: Partial<Omit<AlertRule, 'id' | 'created_at' | 'updated_at'>>) => Promise<void>;
  deleteAlertRule: (id: string) => Promise<void>;
  toggleAlertRule: (id: string) => Promise<void>;

  // Alert history
  dismissAlert: (alertId: string) => Promise<void>;
  clearAlertHistory: () => Promise<void>;
  dismissToast: (alertId: string) => void;

  /**
   * Delivery: turn every `fired_alerts` row in `alertHistory` that this session
   * has not seen, is not dismissed, and fired during this session into a toast,
   * once. Never evaluates a rule and never writes `fired_alerts`. Call it after
   * `fetchAlertHistory`; it records the read's health in `alertEvalHealth`.
   */
  surfaceFiredAlerts: () => void;
}

/** TTL for filter-independent fetches (alert rules & history). */
const ALERT_FETCH_TTL_MS = 60_000; // 60 seconds

/**
 * Report a failed alert write and hand the failure back to the caller.
 *
 * The detail is `extractMessage(err)`: IPC rejects with a serialized AppError
 * OBJECT, never an Error, so the `instanceof Error ? .. : String(err)` ladder
 * these sites used toasted "Failed to create alert rule: [object Object]".
 * Rethrowing lets a caller that awaits keep its state: AlertRulesPanel closes
 * the rule form only when the write landed, so a refused save no longer drops
 * the operator's draft. Every caller catches with silentCatch, so this stays
 * the one toast.
 */
function failAlertWrite(context: string, frame: string, err: unknown): never {
  toastCatch(`alertSlice:${context}`, `${frame} ${extractMessage(err)}`)(err);
  throw err;
}

export const createAlertSlice: StateCreator<OverviewStore, [], [], AlertSlice> = (set, get) => ({
  alertRules: [],
  alertHistory: [],
  alertRulesLoading: false,
  alertHistoryLoading: false,
  alertRulesError: null,
  alertHistoryError: null,
  _alertRulesFetchedAt: 0,
  _alertHistoryFetchedAt: 0,
  activeToasts: [],
  alertEvalHealth: { lastEvalAt: null, lastError: null },
  _toastedAlertIds: new Set<string>(),
  _alertSessionStartedAt: Date.now(),

  fetchAlertRules: async (force) => {
    if (!force && Date.now() - get()._alertRulesFetchedAt < ALERT_FETCH_TTL_MS) return;
    set({ alertRulesLoading: true });
    try {
      const rules = await api.listAlertRules();
      set({
        alertRules: rules,
        alertRulesLoading: false,
        alertRulesError: null,
        _alertRulesFetchedAt: Date.now(),
      });
    } catch (err) {
      const msg = extractMessage(err);
      set({ alertRulesLoading: false, alertRulesError: msg });
      toastCatch("alertSlice:fetchAlertRules", `${en.alerts.error_load_rules} ${msg}`)(err);
    }
  },

  fetchAlertHistory: async (force) => {
    if (!force && Date.now() - get()._alertHistoryFetchedAt < ALERT_FETCH_TTL_MS) return;
    set({ alertHistoryLoading: true });
    try {
      const history = await api.listFiredAlerts(MAX_ALERT_HISTORY);
      set({ alertHistory: history, alertHistoryLoading: false, alertHistoryError: null, _alertHistoryFetchedAt: Date.now() });
    } catch (err) {
      // Was an empty `catch {}`: no telemetry and no state, so the panel and
      // the Alerts card read a failed read as "All clear - no alerts fired".
      silentCatch("alertSlice:fetchAlertHistory")(err);
      set({ alertHistoryLoading: false, alertHistoryError: extractMessage(err) });
    }
  },

  addAlertRule: async (rule) => {
    try {
      const created = await api.createAlertRule({
        name: rule.name,
        metric: rule.metric,
        operator: rule.operator,
        threshold: rule.threshold,
        severity: rule.severity,
        persona_id: rule.persona_id,
        enabled: rule.enabled,
      });
      set((state) => ({ alertRules: [created, ...state.alertRules] }));
    } catch (err) {
      failAlertWrite("addAlertRule", en.alerts.error_create_rule, err);
    }
  },

  updateAlertRule: async (id, updates) => {
    try {
      const updated = await api.updateAlertRule(id, {
        name: updates.name,
        metric: updates.metric,
        operator: updates.operator,
        threshold: updates.threshold,
        severity: updates.severity,
        persona_id: updates.persona_id,
        enabled: updates.enabled,
      });
      set((state) => ({ alertRules: state.alertRules.map(r => r.id === id ? updated : r) }));
    } catch (err) {
      failAlertWrite("updateAlertRule", en.alerts.error_update_rule, err);
    }
  },

  deleteAlertRule: async (id) => {
    // Optimistic: remove from list immediately
    const prevRules = get().alertRules;
    set((state) => ({ alertRules: state.alertRules.filter(r => r.id !== id) }));
    try {
      await api.deleteAlertRule(id);
    } catch (err) {
      // Revert optimistic removal
      set({ alertRules: prevRules });
      failAlertWrite("deleteAlertRule", en.alerts.error_delete_rule, err);
    }
  },

  toggleAlertRule: async (id) => {
    // Optimistic: flip enabled state immediately
    const prevRules = get().alertRules;
    set((state) => ({
      alertRules: state.alertRules.map(r =>
        r.id === id ? { ...r, enabled: !r.enabled } : r
      ),
    }));
    try {
      const toggled = await api.toggleAlertRule(id);
      // Reconcile with authoritative backend state
      set((state) => ({ alertRules: state.alertRules.map(r => r.id === id ? toggled : r) }));
    } catch (err) {
      // Revert optimistic toggle
      set({ alertRules: prevRules });
      failAlertWrite("toggleAlertRule", en.alerts.error_toggle_rule, err);
    }
  },

  dismissAlert: async (alertId) => {
    try {
      await api.dismissFiredAlert(alertId);
      set((state) => ({
        alertHistory: state.alertHistory.map(a => a.id === alertId ? { ...a, dismissed: true } : a),
      }));
    } catch (err) {
      failAlertWrite("dismissAlert", en.alerts.error_dismiss, err);
    }
  },

  clearAlertHistory: async () => {
    try {
      await api.clearFiredAlerts();
      set({ alertHistory: [] });
    } catch (err) {
      failAlertWrite("clearAlertHistory", en.alerts.error_clear_history, err);
    }
  },

  dismissToast: (alertId) => {
    set((state) => ({ activeToasts: state.activeToasts.filter(t => t.id !== alertId) }));
  },

  surfaceFiredAlerts: () => {
    const { alertHistory, alertHistoryError, _toastedAlertIds, _alertSessionStartedAt } = get();
    const checkedAt = new Date().toISOString();
    // A failed read is a failed delivery pass, never "nothing fired".
    if (alertHistoryError) {
      set({ alertEvalHealth: { lastEvalAt: checkedAt, lastError: alertHistoryError } });
      return;
    }

    const fresh: FiredAlert[] = [];
    // Rebuilt from the current history so the set stays bounded by
    // MAX_ALERT_HISTORY instead of growing for the life of the session.
    const seen = new Set<string>();
    for (const alert of alertHistory) {
      seen.add(alert.id);
      if (_toastedAlertIds.has(alert.id) || alert.dismissed) continue;
      const firedAt = Date.parse(alert.fired_at);
      // Fired before this session (or unparseable): it is history, shown in the
      // history panel, not a new notification.
      if (Number.isNaN(firedAt) || firedAt < _alertSessionStartedAt) continue;
      fresh.push(alert);
    }

    set((state) => ({
      _toastedAlertIds: seen,
      alertEvalHealth: { lastEvalAt: checkedAt, lastError: null },
      ...(fresh.length > 0
        ? { activeToasts: [...state.activeToasts, ...fresh.reverse()].slice(-MAX_ACTIVE_TOASTS) }
        : {}),
    }));
  },
});
