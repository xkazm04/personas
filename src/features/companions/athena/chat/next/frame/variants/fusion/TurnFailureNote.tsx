/**
 * Fusion · the line under an operator message whose turn did not complete.
 *
 * Two plain sentences, because the two causes read differently to the person
 * who asked: the turn errored (`failed`), or the app stopped under it
 * (`interrupted`). The Retry re-sends THIS message's text; it is offered only
 * while this is the newest ask, since an older failure the operator already
 * moved past would otherwise re-ask a stale question.
 */

import { RotateCcw } from 'lucide-react';
import Button from '@/features/shared/components/buttons/Button';
import { useTranslation } from '@/i18n/useTranslation';
import type { TurnFailure } from '../../../exchange';

export function TurnFailureNote({
  failure,
  askText,
  canRetry,
  onSend,
}: {
  failure: TurnFailure;
  /** The failed message's own text, never "the thread's last message". */
  askText: string;
  canRetry: boolean;
  onSend: (text: string) => void;
}) {
  const { t } = useTranslation();
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1" role="status" data-testid="companion-fusion-turn-failed">
      <span className="typo-caption text-status-error" data-failure={failure}>
        {failure === 'interrupted' ? t.athena.turn_interrupted : t.athena.turn_failed}
      </span>
      {canRetry && (
        <Button
          type="button"
          variant="ghost"
          size="xs"
          onClick={() => onSend(askText)}
          icon={<RotateCcw className="w-3 h-3" aria-hidden />}
          data-testid="companion-fusion-turn-retry"
        >
          {t.common.retry}
        </Button>
      )}
    </div>
  );
}
