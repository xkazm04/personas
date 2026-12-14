import { useState } from 'react';
import { motion } from 'framer-motion';
import { AlertTriangle, XCircle, DatabaseZap, History } from 'lucide-react';
import type { RotationStatus } from '@/api/vault/rotation';
import { formatRelativeTime } from '@/lib/utils/formatters';
import { AnomalyScorePanel } from '@/features/vault/sub_credentials/components/features/AnomalyScorePanel';
import { RotationPolicyControls } from '@/features/vault/sub_credentials/components/features/RotationPolicyControls';
import EmptyState from '@/features/shared/components/feedback/ScenarioEmptyState';
import { useTranslation } from '@/i18n/useTranslation';
import { useReducedMotion } from '@/hooks/utility/interaction/useMotion';
import { useThemeStore } from '@/stores/themeStore';
import Button from '@/features/shared/components/buttons/Button';

/** Bottom 24px fade so the scroll boundary dissolves instead of cutting off abruptly. */
const HISTORY_FADE_MASK =
  'linear-gradient(to bottom, black calc(100% - 24px), transparent 100%)';

/** Shape-matched shimmer rows (dot + text + time) shown while history is loading. */
function RotationHistorySkeleton() {
  const widths = ['62%', '46%', '70%'];
  return (
    <div className="space-y-1.5" aria-hidden="true" data-testid="rotation-history-skeleton">
      {widths.map((w, i) => (
        <div key={i} className="flex items-center gap-2">
          <span className="w-1.5 h-1.5 rounded-full bg-primary/10 animate-pulse shrink-0" />
          <span className="h-3 rounded-interactive bg-primary/10 animate-pulse" style={{ width: w }} />
          <span className="h-3 w-10 rounded-interactive bg-primary/10 animate-pulse ml-auto shrink-0" />
        </div>
      ))}
    </div>
  );
}

/** One status -> tone map for the summary line and the timeline, so they never
 *  disagree. `skipped` (the engine chose not to rotate) is not a failure: amber. */
export function rotationStatusTone(status: string): { text: string; dot: string } {
  switch (status) {
    case 'success':
      return { text: 'text-status-success/60', dot: 'bg-status-success text-status-success' };
    case 'failed':
      return { text: 'text-status-error/60', dot: 'bg-status-error text-status-error' };
    default:
      return { text: 'text-status-warning/60', dot: 'bg-status-warning/60 text-status-warning' };
  }
}

interface CredentialRotationSectionProps {
  credentialId: string;
  rotationStatus: RotationStatus | null;
  rotationCountdown: string | null;
  isOAuth?: boolean;
  /** True until the first rotation-status fetch resolves; drives the history skeleton. */
  isLoadingHistory?: boolean;
  onRefresh: () => Promise<void>;
  onHealthcheck: (id: string) => void;
}

export function CredentialRotationSection({
  credentialId,
  rotationStatus,
  rotationCountdown,
  isOAuth,
  isLoadingHistory = false,
  onRefresh,
  onHealthcheck,
}: CredentialRotationSectionProps) {
  const { t, tx } = useTranslation();
  const [actionError, setActionError] = useState<string | null>(null);
  const prefersReducedMotion = useReducedMotion();
  const appReduceMotion = useThemeStore((s) => s.reduceMotion);
  const animateHistory = !prefersReducedMotion && !appReduceMotion;

  const anomalyScore = rotationStatus?.anomaly_score ?? null;
  const showAnomalyPanel = anomalyScore && anomalyScore.sample_count > 0;

  const recentHistory = rotationStatus?.recent_history ?? [];
  // Render the history block while loading (skeleton) or once a status has
  // resolved (list or empty state). When the status never arrives — e.g. a
  // failed fetch leaves it null — keep the section hidden, matching prior behavior.
  const showHistorySection = isLoadingHistory || rotationStatus !== null;

  return (
    <div className="space-y-3">
      {/* Corrupted Healthcheck Warning */}
      {rotationStatus?.healthcheck_corrupted && (
        <div className="flex items-start gap-2 px-3 py-2 rounded-modal bg-status-warning/10 border border-status-warning/20 typo-body text-status-warning">
          <DatabaseZap className="w-3.5 h-3.5 mt-0.5 shrink-0" />
          <span>{t.vault.rotation_section.corrupted_warning}</span>
        </div>
      )}

      {/* Windowed Anomaly Score Panel */}
      {showAnomalyPanel && (
        <AnomalyScorePanel
          score={anomalyScore}
          tolerance={rotationStatus?.anomaly_tolerance ?? 0.8}
        />
      )}

      {/* Legacy Anomaly Warning (only if no windowed data available) */}
      {!showAnomalyPanel && rotationStatus?.anomaly_detected && (
        <div className="flex items-start gap-2 px-3 py-2 rounded-modal bg-status-warning/10 border border-status-warning/20 typo-body text-status-warning">
          <AlertTriangle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
          <span>{t.vault.rotation_section.anomaly_warning}</span>
        </div>
      )}

      {/* Action error banner */}
      {actionError && (
        <div className="flex items-start gap-2 px-3 py-2 rounded-modal bg-status-error/10 border border-status-error/20 typo-body text-status-error">
          <XCircle className="w-3.5 h-3.5 mt-0.5 shrink-0" />
          <span className="flex-1">{actionError}</span>
          <Button type="button" onClick={() => setActionError(null)} variant="ghost" size="icon-sm" className="shrink-0">
            <XCircle className="w-3 h-3" />
          </Button>
        </div>
      )}

      {/* Rotation Policy Controls */}
      {rotationStatus && (
        <RotationPolicyControls
          credentialId={credentialId}
          rotationStatus={rotationStatus}
          rotationCountdown={rotationCountdown}
          isOAuth={isOAuth}
          onRefresh={onRefresh}
          onHealthcheck={onHealthcheck}
          onError={setActionError}
        />
      )}

      {/* Last Rotation Info */}
      {rotationStatus?.last_rotated_at && (
        <div className="typo-body text-foreground">
          {tx(t.vault.rotation_section.last_rotated, { time: formatRelativeTime(rotationStatus.last_rotated_at) })}
          {rotationStatus.last_status && (
            <span
              data-testid="rotation-last-status"
              className={`ml-1.5 ${rotationStatusTone(rotationStatus.last_status).text}`}
            >
              ({rotationStatus.last_status})
            </span>
          )}
        </div>
      )}

      {/* Rotation History Timeline */}
      {showHistorySection && (
        <>
          <div className="border-t border-hair" />
          <div className="space-y-1.5">
            <p className="typo-eyebrow text-foreground">{t.vault.rotation_section.history}</p>
            {isLoadingHistory ? (
              <RotationHistorySkeleton />
            ) : recentHistory.length === 0 ? (
              <EmptyState
                icon={History}
                title={t.vault.rotation_section.history_empty_title}
                subtitle={t.vault.rotation_section.history_empty_subtitle}
                size="sm"
              />
            ) : (
              <div
                className="space-y-1 max-h-[160px] overflow-y-auto"
                style={{ maskImage: HISTORY_FADE_MASK, WebkitMaskImage: HISTORY_FADE_MASK }}
              >
                {recentHistory.map((entry, index) => (
                  <motion.div
                    key={entry.id}
                    className="flex items-start gap-2 typo-body"
                    data-testid={`rotation-history-${entry.id}`}
                    initial={animateHistory ? { opacity: 0, y: 6 } : false}
                    animate={animateHistory ? { opacity: 1, y: 0 } : undefined}
                    transition={animateHistory ? { delay: Math.min(index * 0.03, 0.3), duration: 0.2, ease: 'easeOut' } : undefined}
                  >
                    <span className={`w-1.5 h-1.5 rounded-full mt-1.5 shrink-0 ring-2 ring-current/20 ${
                      rotationStatusTone(entry.status).dot
                    }`} />
                    <div className="flex-1 min-w-0">
                      <span className="text-foreground font-mono">{entry.rotation_type}</span>
                      {entry.detail && (
                        <span className="text-foreground ml-1.5 truncate">{entry.detail}</span>
                      )}
                    </div>
                    <span className="text-foreground shrink-0">
                      {formatRelativeTime(entry.created_at)}
                    </span>
                  </motion.div>
                ))}
              </div>
            )}
          </div>
        </>
      )}
    </div>
  );
}
