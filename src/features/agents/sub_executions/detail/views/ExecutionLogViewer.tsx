import { useState, useCallback, useMemo } from 'react';
import { copyText } from '@/hooks/utility/interaction/useCopyToClipboard';
import { ChevronDown, ChevronRight, FileText, AlertTriangle } from 'lucide-react';
import { CopyButton } from '@/features/shared/components/buttons';
import { useTranslation } from '@/i18n/useTranslation';
import { classifyLine, TERMINAL_STYLE_MAP } from '@/lib/utils/terminalColors';
import { silentCatch } from '@/lib/silentCatch';
import Button from '@/features/shared/components/buttons/Button';
import { fetchReplayLines, REPLAY_MAX_LINES } from '../../replay/fetchReplayLines';

/**
 * Lines rendered at once, from the END of the log: a run's failure is at its
 * tail. "Show earlier lines" widens the window by the same step. The whole log
 * (up to REPLAY_MAX_LINES) is always what Copy hands over.
 */
const LOG_TAIL_WINDOW = 500;

const WARNING_BANNER = 'animate-fade-slide-in flex items-center gap-2 mb-2 p-2.5 bg-status-warning/10 border border-status-warning/25 rounded-modal typo-body text-status-warning';

interface ExecutionLogViewerProps {
  executionId: string;
  personaId: string | null;
  /** When true, the backend flagged this log file as possibly incomplete
   *  (dropped output due to a write error) — surface a warning banner. */
  logTruncated?: boolean;
}

export function ExecutionLogViewer({ executionId, personaId, logTruncated = false }: ExecutionLogViewerProps) {
  const { t, tx } = useTranslation();
  const e = t.agents.executions;
  const [showLog, setShowLog] = useState(false);
  // The record, never a UI string: the empty-log NOTICE renders from `[]`.
  const [logLines, setLogLines] = useState<string[] | null>(null);
  const [logLoading, setLogLoading] = useState(false);
  const [logError, setLogError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [tailSize, setTailSize] = useState(LOG_TAIL_WINDOW);

  // Paged forward to the end of the log. One 500-line page used to be the
  // whole "log" here and in Copy, so a long run's failure was never shown.
  const loadLines = useCallback(
    () => fetchReplayLines(executionId, personaId ?? '', false),
    [executionId, personaId],
  );

  const handleCopyLog = useCallback(() => {
    const doCopy = (content: string) => {
      copyText(content).then(() => {
        setCopied(true);
        setLogError(null);
        setTimeout(() => setCopied(false), 2000);
      }).catch((err) => {
        silentCatch('ExecutionLogViewer:copyText')(err);
        setLogError(e.copy_log_failed);
      });
    };
    if (logLines !== null) {
      doCopy(logLines.join('\n'));
    } else {
      loadLines().then((lines) => {
        setLogLines(lines);
        doCopy(lines.join('\n'));
      }).catch((err) => {
        silentCatch('ExecutionLogViewer:getExecutionLogLines')(err);
        setLogError(e.copy_log_failed);
      });
    }
  }, [logLines, loadLines, e.copy_log_failed]);

  // Classify only the rendered tail; the DOM stays bounded by the window.
  const styledLines = useMemo(() => {
    if (logLines === null) return null;
    return logLines.slice(-tailSize).map((line) => ({
      line,
      cls: TERMINAL_STYLE_MAP[classifyLine(line)] || 'text-ink-1',
    }));
  }, [logLines, tailSize]);

  const handleToggleLog = useCallback(async () => {
    if (showLog) {
      setShowLog(false);
      return;
    }
    setShowLog(true);
    if (logLines !== null) return;
    setLogLoading(true);
    setLogError(null);
    try {
      setLogLines(await loadLines());
    } catch (err) {
      setLogError(err instanceof Error ? err.message : e.failed_to_load_log);
    } finally {
      setLogLoading(false);
    }
  }, [showLog, logLines, loadLines, e.failed_to_load_log]);

  const total = logLines?.length ?? 0;
  // Exactly the ceiling means the log may go on: say so wherever the lines
  // can be read or copied, so a clipped log is never presented as the log.
  const atCeiling = total >= REPLAY_MAX_LINES;
  const hidden = Math.max(0, total - tailSize);

  return (
    <div>
      <div className="flex items-center gap-2 mb-2">
        <Button
          type="button"
          onClick={handleToggleLog}
          aria-expanded={showLog}
          variant="ghost"
          size="sm"
          icon={showLog ? <ChevronDown className="w-4 h-4" /> : <ChevronRight className="w-4 h-4" />}
        >
          <FileText className="w-4 h-4" />
          {e.execution_log}
        </Button>
        <CopyButton copied={copied} onCopy={handleCopyLog} tooltip={e.copy_log_tooltip} />
      </div>
      {/* Outside the disclosure: a Copy that fails while the log is COLLAPSED
          used to set this message into a branch that was not rendered. The
          ceiling notice sits here for the same reason: Copy works collapsed. */}
      {logError && (
        <div className="mb-2 p-4 bg-status-error/10 border border-status-error/20 rounded-modal typo-code text-status-error">
          {logError}
        </div>
      )}
      {atCeiling && (
        <div role="note" data-testid="log-ceiling-notice" className={WARNING_BANNER}>
          <AlertTriangle className="w-4 h-4 flex-shrink-0" />
          {tx(e.log_line_ceiling, { count: REPLAY_MAX_LINES.toLocaleString() })}
        </div>
      )}
      {showLog && (
          <div>
            {logTruncated && (
              <div className={WARNING_BANNER}>
                <AlertTriangle className="w-4 h-4 flex-shrink-0" />
                {e.log_truncated_banner}
              </div>
            )}
            {logLoading && <LogGhostLines label={e.loading_log} />}
            {logLines !== null && total === 0 && !logLoading && !logError && (
              <div className="p-4 bg-background/50 border border-hair rounded-modal typo-body text-ink-1">
                {e.log_empty}
              </div>
            )}
            {hidden > 0 && !logLoading && (
              <div data-testid="log-tail-notice" className="flex items-center gap-2 mb-2 typo-body text-ink-2">
                <span>{tx(e.log_tail_window, { shown: (total - hidden).toLocaleString(), total: total.toLocaleString() })}</span>
                <Button type="button" variant="ghost" size="sm" onClick={() => setTailSize((w) => w + LOG_TAIL_WINDOW)}>
                  {e.log_show_earlier}
                </Button>
              </div>
            )}
            {styledLines !== null && total > 0 && !logLoading && (
              <div className="p-4 bg-background/50 border border-hair rounded-modal typo-code overflow-x-auto max-h-96 overflow-y-auto whitespace-pre-wrap break-words">
                {styledLines.map((entry, i) => (
                  <div key={hidden + i} className={entry.cls}>
                    {entry.line}
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
    </div>
  );
}

// LogGhostLines — the cold state for the log region (docs/design/overview-loading.md):
// the real log container with bars where the lines will be, so nothing shifts
// when the content lands. The 120ms stagger holds opacity at 0, so a log that
// arrives quickly paints no ghost at all; that delay IS the anti-flash.

/** Deterministic width variation so the bars read as log lines, not a barcode. */
const LOG_GHOST_WIDTHS = ['w-[78%]', 'w-[52%]', 'w-[91%]', 'w-[41%]', 'w-[67%]', 'w-[85%]'];

function LogGhostLines({ label }: { label: string }) {
  return (
    <div
      role="status"
      aria-label={label}
      className="p-4 bg-background/50 border border-hair rounded-modal typo-code space-y-2"
    >
      {LOG_GHOST_WIDTHS.map((width, i) => (
        <div
          key={i}
          aria-hidden="true"
          className={`h-3 rounded-interactive bg-primary/[0.06] animate-fade-in ${width}`}
          style={{ animationDelay: `${120 + i * 35}ms` }}
        />
      ))}
    </div>
  );
}
