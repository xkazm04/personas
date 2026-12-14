import { useCallback, useMemo, type CSSProperties } from 'react';
import { CheckCircle2, AlertTriangle, ShieldAlert, X } from 'lucide-react';
import { m, AnimatePresence, useReducedMotion } from 'framer-motion';
import { useToastStore, MAX_VISIBLE_TOASTS } from '@/stores/toastStore';
import type { StandardToast, HealingToast } from '@/stores/toastStore';
import { classifyErrorFull } from '@/lib/errors/errorPipeline';
import { applyErrorAction, isGlobalErrorAction } from '@/lib/errors/errorActionNav';
import { useTranslation } from '@/i18n/useTranslation';
import { resolveErrorTranslated, friendlySeverityTranslated } from '@/i18n/useTranslatedError';
import { Z_INDEX_TOAST } from '@/lib/ui/BaseModal';
import { useToastTimer } from './useToastTimer';

// ---------------------------------------------------------------------------
// Severity styles (healing toasts)
// ---------------------------------------------------------------------------

const SEVERITY_STYLES: Record<string, { border: string; icon: string; badge: string; progress: string }> = {
  critical: {
    border: 'border-red-500/30',
    icon: 'text-red-400',
    badge: 'bg-red-500/15 text-red-400 border-red-500/20',
    progress: 'bg-red-500/40',
  },
  high: {
    border: 'border-orange-500/30',
    icon: 'text-orange-400',
    badge: 'bg-orange-500/15 text-orange-400 border-orange-500/20',
    progress: 'bg-orange-500/40',
  },
  medium: {
    border: 'border-amber-500/30',
    icon: 'text-amber-400',
    badge: 'bg-amber-500/15 text-amber-400 border-amber-500/20',
    progress: 'bg-amber-500/40',
  },
  low: {
    border: 'border-blue-500/30',
    icon: 'text-blue-400',
    badge: 'bg-blue-500/15 text-blue-400 border-blue-500/20',
    progress: 'bg-blue-500/40',
  },
};

// ---------------------------------------------------------------------------
// Standard toast item
// ---------------------------------------------------------------------------

function StandardToastItem({ toast, onDismiss }: { toast: StandardToast; onDismiss: (id: string) => void }) {
  const { t } = useTranslation();
  const { elapsedLabel, isPaused, onMouseEnter, onMouseLeave } = useToastTimer(toast, onDismiss);

  // Classify once per message (memoized in the pipeline; useMemo also stops the
  // per-second elapsed-label re-render from re-reading it). Error toasts flow
  // through the full funnel → friendly copy + optional nav action.
  const classified = useMemo(
    () => (toast.type === 'error' ? classifyErrorFull(toast.message) : null),
    [toast.type, toast.message],
  );

  // Resolve user-facing copy through the TRANSLATED registry. `classifyErrorFull`
  // resolves against the English `errorRegistry`, so every error toast rendered
  // English in all 14 locales — 596 call sites, and one line. `t` is already in
  // scope; `resolveErrorTranslated` is fully populated and CI-checked for parity
  // across 13 locales. `classified` is still what carries the nav action.
  const friendly = useMemo(
    () => (toast.type === 'error' ? resolveErrorTranslated(t, toast.message) : null),
    [t, toast.type, toast.message],
  );

  // A registry miss returns the generic fallback, never null, so the old
  // `friendly?.message ?? toast.message` had an UNREACHABLE right branch: the
  // caller's own message was always discarded. Measured by executing all 62
  // matchers against every caller-authored string — 94 strings, 0 reached the
  // user. "Retry limit reached — this event cannot be retried again." rendered
  // as "Something went wrong." `unclassified` means unmatched
  // (errorRegistry.ts:20), and an unmatched caller string is strictly more
  // specific than the generic, so it wins.
  const matched = friendly !== null && friendly.category !== 'unclassified';
  const displayMessage = matched ? friendly.message : toast.message;

  // Surface the funnel's navigation action on the toast when it's executable
  // without a persona context (Vault / Triggers). An explicit `toast.action`
  // set by the caller always wins.
  const explanationAction = classified?.explanation?.action ?? null;
  const navAction =
    !toast.action && explanationAction && isGlobalErrorAction(explanationAction)
      ? explanationAction
      : null;

  return (
    <div
      onMouseEnter={onMouseEnter}
      onMouseLeave={onMouseLeave}
      className={`rounded-xl border shadow-elevation-3 backdrop-blur-md overflow-hidden ${
        toast.type === 'success'
          ? 'bg-emerald-950/90 border-emerald-500/25 text-emerald-300'
          : toast.type === 'warning'
            ? 'bg-amber-950/90 border-amber-500/25 text-amber-300'
            : 'bg-red-950/90 border-red-500/25 text-red-300'
      }`}
    >
      <div className="flex items-start gap-2.5 px-4 py-2.5">
        {toast.type === 'success' ? (
          <CheckCircle2 className="w-4 h-4 flex-shrink-0 mt-0.5" />
        ) : (
          // warning + error share the AlertTriangle icon; the color band on
          // the container is the differentiator. ARIA-wise warning is polite,
          // error is assertive — handled in the store's announceImperative.
          <AlertTriangle className="w-4 h-4 flex-shrink-0 mt-0.5" />
        )}
        <div className="flex-1 min-w-0">
          {/* Clamped because the unclassified branch renders the caller's or
              backend's string verbatim. Of 25 real AppError Display strings,
              17 match neither registry, and those can be arbitrarily long
              ("Database error: UNIQUE constraint failed: personas.name").
              The healing variant has always clamped; the standard one did not. */}
          <span className="typo-heading block line-clamp-3 break-words">{displayMessage}</span>
          {matched && friendly?.suggestion && (
            <span className="typo-caption opacity-70 block mt-0.5">{friendly.suggestion}</span>
          )}
          {toast.action && (
            <button
              type="button"
              onClick={() => { toast.action!.onClick(); onDismiss(toast.id); }}
              className="mt-1 typo-caption underline underline-offset-2 opacity-90 hover:opacity-100 transition-opacity"
            >
              {toast.action.label}
            </button>
          )}
          {navAction && (
            <button
              type="button"
              onClick={() => { applyErrorAction(navAction); onDismiss(toast.id); }}
              className="mt-1 inline-flex items-center gap-1 typo-caption underline underline-offset-2 opacity-90 hover:opacity-100 transition-opacity"
            >
              <navAction.icon className="w-3 h-3" />
              {navAction.label}
            </button>
          )}
        </div>
        <span className="typo-caption opacity-50 tabular-nums flex-shrink-0">{elapsedLabel}</span>
        <button
          type="button"
          onClick={() => onDismiss(toast.id)}
          aria-label={t.common.dismiss_notification}
          className="ml-1 opacity-60 hover:opacity-100 transition-opacity flex-shrink-0"
        >
          <X className="w-3.5 h-3.5" />
        </button>
      </div>

      {/* Auto-dismiss progress bar — CSS animation so pause/resume is smooth */}
      <div className="h-0.5 bg-black/20">
        <div
          data-paused={isPaused ? 'true' : 'false'}
          className={`animate-toast-progress h-full ${
            toast.type === 'success'
              ? 'bg-emerald-400/50'
              : toast.type === 'warning'
                ? 'bg-amber-400/50'
                : 'bg-red-400/50'
          }`}
          style={{ '--toast-duration': `${toast.duration}ms` } as CSSProperties}
        />
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Healing toast item
// ---------------------------------------------------------------------------

function HealingToastItem({ toast, onDismiss }: { toast: HealingToast; onDismiss: (id: string) => void }) {
  const { t } = useTranslation();
  const styles = SEVERITY_STYLES[toast.severity] ?? SEVERITY_STYLES.medium!;
  const { elapsedLabel, isPaused, onMouseEnter, onMouseLeave } = useToastTimer(toast, onDismiss);

  const handleResolve = useCallback(async () => {
    const { useOverviewStore } = await import("@/stores/overviewStore");
    // Pass the toast's own persona id. Without it the slice looks the issue up
    // in `healingIssues`, which a toast raised on any page has no guarantee of
    // holding (never fetched, still in flight, or past its 100-row window):
    // the resolve then refused with "no persona_id available" while the toast
    // dismissed itself as if it had worked.
    // A failed resolve keeps the toast (the slice already reported why), so the
    // issue is not dismissed from view while it stays open.
    if (await useOverviewStore.getState().resolveHealingIssue(toast.issueId, toast.personaId)) {
      onDismiss(toast.id);
    }
  }, [toast.issueId, toast.personaId, toast.id, onDismiss]);

  return (
    <div
      onMouseEnter={onMouseEnter}
      onMouseLeave={onMouseLeave}
      className={`rounded-xl border ${styles.border} bg-background/95 backdrop-blur-md shadow-elevation-3 overflow-hidden`}
    >
      <div className="px-3.5 py-3 space-y-2">
        {/* Header */}
        <div className="flex items-start gap-2.5">
          <ShieldAlert className={`w-4 h-4 mt-0.5 flex-shrink-0 ${styles.icon}`} />
          <div className="flex-1 min-w-0">
            <div className="flex items-center gap-2">
              <span className="typo-heading text-foreground/90 truncate">
                {toast.message}
              </span>
              <span className={`typo-caption px-1.5 py-0.5 rounded border flex-shrink-0 ${styles.badge}`}>
                {friendlySeverityTranslated(t, toast.severity)}
              </span>
            </div>
            <span className="typo-body text-foreground mt-0.5 block">
              {toast.personaName}
            </span>
          </div>
          <span className="typo-caption text-foreground tabular-nums flex-shrink-0">{elapsedLabel}</span>
          <button
            type="button"
            onClick={() => onDismiss(toast.id)}
            aria-label={t.common.dismiss_notification}
            className="text-foreground hover:text-foreground transition-colors flex-shrink-0"
          >
            <X className="w-3.5 h-3.5" />
          </button>
        </div>

        {/* Suggested fix */}
        {toast.suggestedFix && (
          <p className="typo-body text-foreground line-clamp-2 pl-6.5">
            {toast.suggestedFix}
          </p>
        )}

        {/* Actions */}
        <div className="flex items-center gap-2 pl-6.5">
          <button
            type="button"
            onClick={handleResolve}
            className="flex items-center gap-1 px-2 py-1 typo-heading rounded-lg bg-emerald-500/15 text-emerald-400 border border-emerald-500/20 hover:bg-emerald-500/25 transition-colors"
          >
            <CheckCircle2 className="w-3 h-3" />
            {t.common.resolve}
          </button>
        </div>
      </div>

      {/* Auto-dismiss progress bar — CSS animation so pause/resume is smooth */}
      <div className="h-0.5 bg-secondary/30">
        <div
          data-paused={isPaused ? 'true' : 'false'}
          className={`animate-toast-progress h-full ${styles.progress}`}
          style={{ '--toast-duration': `${toast.duration}ms` } as CSSProperties}
        />
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Unified toast stack
// ---------------------------------------------------------------------------

const TOAST_STACK_STYLE: CSSProperties = { zIndex: Z_INDEX_TOAST };

export function ToastContainer() {
  const { t, tx } = useTranslation();
  const toasts = useToastStore((s) => s.toasts);
  const dismiss = useToastStore((s) => s.dismiss);
  const reduceMotion = useReducedMotion();

  const handleDismiss = useCallback(
    (id: string) => dismiss(id),
    [dismiss],
  );

  // Sort by priority descending (highest priority on top), then by timestamp (newest first)
  const sorted = useMemo(
    () => [...toasts].sort((a, b) => b.priority - a.priority || b.timestamp - a.timestamp),
    [toasts],
  );

  const visible = sorted.slice(0, MAX_VISIBLE_TOASTS);
  const overflowCount = sorted.length - visible.length;

  const initial = reduceMotion ? { opacity: 0 } : { opacity: 0, x: 32, scale: 0.96 };
  const animate = { opacity: 1, x: 0, scale: 1 };
  const exit = reduceMotion ? { opacity: 0 } : { opacity: 0, x: '100%' };
  const transition = { duration: 0.2, ease: 'easeIn' as const };

  // The stack paints above every portal modal (Z_INDEX_TOAST, derived from BaseModal's
  // tier) - at z-50 a toast raised from inside a modal sat behind its backdrop and
  // expired unseen. The container is not portalled: its only DOM ancestor (the App
  // root) forms no stacking context once fonts are ready, so the z-index reaches the
  // document's root stacking context where the body-portalled modals live.
  return (
    <div
      className="fixed bottom-4 right-4 flex flex-col-reverse gap-2 pointer-events-none max-w-sm"
      style={TOAST_STACK_STYLE}
      role="status"
      aria-live="polite"
      aria-relevant="additions removals"
    >
      <AnimatePresence initial={false}>
        {/* Overflow counter — sits below the stack via flex-col-reverse ordering */}
        {overflowCount > 0 && (
          <m.div
            key="toast-overflow-chip"
            initial={initial}
            animate={animate}
            exit={exit}
            transition={transition}
            className="pointer-events-auto self-end rounded-lg bg-secondary/80 backdrop-blur-sm border border-primary/10 px-2.5 py-1 typo-caption text-foreground"
          >
            {tx(t.common.toast_overflow, { count: overflowCount })}
          </m.div>
        )}

        {visible.map((toast) => (
          <m.div
            key={toast.id}
            layout={!reduceMotion}
            initial={initial}
            animate={animate}
            exit={exit}
            transition={transition}
            className="pointer-events-auto"
          >
            {toast.kind === 'healing' ? (
              <HealingToastItem toast={toast} onDismiss={handleDismiss} />
            ) : (
              <StandardToastItem toast={toast} onDismiss={handleDismiss} />
            )}
          </m.div>
        ))}
      </AnimatePresence>
    </div>
  );
}
