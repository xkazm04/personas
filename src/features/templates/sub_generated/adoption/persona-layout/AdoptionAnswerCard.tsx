import { useCallback, useEffect, useMemo, useState } from 'react';
import { ChevronLeft, ChevronRight, Check, Power } from 'lucide-react';
import { useTranslation } from '@/i18n/useTranslation';
import type { TransformQuestionResponse } from '@/api/templates/n8nTransform';
import type { GlyphDimension } from '@/features/shared/glyph';
import { DIM_META } from '@/features/shared/glyph/dimMeta';
import { DIM_LABEL } from '@/features/shared/glyph/persona-sigil';
import { ComposerPickerShell } from '@/features/agents/sub_glyph/commandPanel/composer/ComposerPickerShell';
import type { DynamicOptionState } from '../useDynamicQuestionOptions';
import { QuestionnaireHeroQuestion } from '../questionnaire/QuestionnaireHeroQuestion';
import {
  isStackable,
  resolveStackableOptions,
} from '../questionnaire/questionnaireHelpers';
import { useQuestionnaireKeyboardNav } from '../questionnaire/useQuestionnaireKeyboardNav';
import Button from '@/features/shared/components/buttons/Button';

interface AdoptionAnswerCardProps {
  /** The dimension whose questions this card is presenting. */
  dim: GlyphDimension;
  /** Questions targeting this dim (already filtered by selectedUseCaseIds). */
  questions: TransformQuestionResponse[];
  /** Map of question id → user answer. */
  userAnswers: Record<string, string>;
  /** Auto-detected question ids (vault match was unambiguous). */
  autoDetectedIds: Set<string>;
  /** Question ids blocked by missing credentials. */
  blockedQuestionIds: Set<string>;
  /** Per-question filtered option lists (vault-narrowed). */
  filteredOptions?: Record<string, string[]>;
  /** Per-question dynamic-source state (Sentry projects, Slack channels…). */
  dynamicOptions?: Record<string, DynamicOptionState>;
  /** Retry handler for dynamic option fetches. */
  onRetryDynamic?: (questionId: string) => void;
  /** Open the inline credential-add modal for a vault category. */
  onAddCredential?: (vaultCategory: string) => void;
  /** Map use_case_id → human title for the "Applies to" line. */
  useCaseTitleById?: Record<string, string>;
  /** Persist an answer for a question id. */
  onAnswerUpdated: (questionId: string, answer: string) => void;
  /** Close the card. Caller clears the active dim. */
  onClose: () => void;

  /** Optional question pin from the parent — when set, the card lands on
   *  THIS question instead of falling back to "first unanswered for the
   *  dim". Story-thread / header-band clicks use this so the activated
   *  question matches what the user picked, even when multiple questions
   *  share a dim. `null` means "no pin — pick first unanswered". */
  pinnedQuestionId?: string | null;

  /** Emitted when the user navigates inside the card (prev / next) so the
   *  parent can keep activeQuestionId in sync — story-thread highlight
   *  follows along instead of staying stuck on the click-pinned id. */
  onQuestionChange?: (questionId: string) => void;

  /** Whether the dim is currently active for the active capability. Drives
   *  the footer toggle's "Enabled / Disabled" copy. Omit when no toggle
   *  affordance is desired. */
  isDimActive?: boolean;

  /** Toggle the active state of the dim. Bound to a "Disable for this
   *  capability" footer button. The parent persists the new state to the
   *  build session row (or persona row in View mode). */
  onToggleDim?: (nextActive: boolean) => void;
}

function unansweredFirst(questions: TransformQuestionResponse[], userAnswers: Record<string, string>): string[] {
  const unanswered = questions.filter((q) => !userAnswers[q.id]);
  const answered = questions.filter((q) => !!userAnswers[q.id]);
  return [...unanswered, ...answered].map((q) => q.id);
}

/**
 * Inline answer card overlay rendered on top of the Persona Sigil when
 * the user clicks a pending petal. Reuses QuestionnaireHeroQuestion for
 * the actual answering UI so widget parity with the Classic tab is
 * preserved. Adds per-dim navigation (previous / next within the dim's
 * questions) and a Close button.
 *
 * When all questions in the dim are answered, the card flips to a
 * "done" state with a Close CTA — letting the user confirm before
 * dismissing.
 */
export function AdoptionAnswerCard({
  dim,
  questions,
  userAnswers,
  autoDetectedIds,
  blockedQuestionIds,
  filteredOptions,
  dynamicOptions,
  onRetryDynamic,
  onAddCredential,
  useCaseTitleById,
  onAnswerUpdated,
  onClose,
  pinnedQuestionId,
  onQuestionChange,
  isDimActive,
  onToggleDim,
}: AdoptionAnswerCardProps) {
  const { t, tx } = useTranslation();

  // Order: unanswered first (most urgent), answered last, stable within each
  // group by source order. The order is FROZEN when the dim opens or its
  // question set changes, never on an answer: re-sorting per keystroke moved
  // the question being typed into to the tail and swapped another one in
  // under the cursor. The user lands on the first unanswered question;
  // pressing Next advances through them.
  const setKey = `${dim}::${questions.map((q) => q.id).join('|')}`;
  const [frozen, setFrozen] = useState(() => ({ key: setKey, order: unansweredFirst(questions, userAnswers) }));
  // The active question is held by id, not by position.
  const [activeId, setActiveId] = useState<string | null>(null);
  if (frozen.key !== setKey) {
    // Adjusting state while rendering (React's documented pattern for state
    // derived from a prop change): re-sort and land on the first unanswered.
    setFrozen({ key: setKey, order: unansweredFirst(questions, userAnswers) });
    setActiveId(null);
  }
  const orderedQuestions = useMemo(() => {
    const byId = new Map(questions.map((q) => [q.id, q]));
    return frozen.order.flatMap((id) => byId.get(id) ?? []);
  }, [frozen.order, questions]);

  // Pin sync — when the parent updates `pinnedQuestionId` (story-thread
  // or header-band click), hold that question. No-op when the pin is null
  // or points at a question that isn't in the current dim's bucket.
  useEffect(() => {
    if (!pinnedQuestionId) return;
    if (orderedQuestions.some((q) => q.id === pinnedQuestionId)) setActiveId(pinnedQuestionId);
  }, [pinnedQuestionId, orderedQuestions]);

  // Derived BEFORE the empty-questions bail so the keyboard hook below sits
  // above every early return — hooks cannot be called conditionally. Each
  // derivation therefore tolerates an undefined active question.
  const heldIdx = orderedQuestions.findIndex((q) => q.id === activeId);
  const activeIdx = heldIdx >= 0 ? heldIdx : 0;
  const activeQuestion = orderedQuestions[activeIdx];
  const isBlocked = !!activeQuestion && blockedQuestionIds.has(activeQuestion.id);
  const isAutoDetected = !!activeQuestion && autoDetectedIds.has(activeQuestion.id);
  const answer = activeQuestion ? (userAnswers[activeQuestion.id] ?? '') : '';
  const options = useMemo(
    () =>
      activeQuestion
        ? resolveStackableOptions(activeQuestion, filteredOptions?.[activeQuestion.id])
        : [],
    [activeQuestion, filteredOptions],
  );
  const stackable = !!activeQuestion && isStackable(activeQuestion, options.length);

  const goTo = useCallback(
    (idx: number) => {
      const clamped = Math.max(0, Math.min(orderedQuestions.length - 1, idx));
      const target = orderedQuestions[clamped];
      if (!target) return;
      setActiveId(target.id);
      onQuestionChange?.(target.id);
    },
    [orderedQuestions, onQuestionChange],
  );
  const goNext = useCallback(() => goTo(activeIdx + 1), [goTo, activeIdx]);
  const goPrev = useCallback(() => goTo(activeIdx - 1), [goTo, activeIdx]);
  // Enter only ever advances here: the card has no submit affordance of its
  // own (the adoption wizard owns that), so `canSubmit` stays false and
  // `onSubmit` is never reached.
  const noSubmit = useCallback(() => {}, []);

  // Digits 1-9 pick a stacked option, Enter advances, arrows step between the
  // dim's questions — the same shortcuts the questionnaire has always
  // implemented but which nothing mounted once this card became the live
  // answering surface.
  useQuestionnaireKeyboardNav({
    currentQuestion: activeQuestion,
    currentOptions: options,
    currentIsStackable: stackable,
    isCurrentBlocked: isBlocked,
    currentAnswered: !!answer,
    isAtEnd: activeIdx >= orderedQuestions.length - 1,
    canSubmit: false,
    next: goNext,
    prev: goPrev,
    onSubmit: noSubmit,
    onAnswerUpdated,
  });

  if (!activeQuestion) {
    return null;
  }

  const unansweredCount = orderedQuestions.filter((q) => !userAnswers[q.id]).length;
  const allAnswered = unansweredCount === 0;

  const dimMeta = DIM_META[dim];
  const dimColor = dimMeta.color;
  const dimLabel = DIM_LABEL[dim];
  const DimIcon = dimMeta.icon;

  const subtitle = allAnswered
    ? t.templates.adopt_modal.persona_layout_dim_all_answered
    : orderedQuestions.length > 1
      ? tx(t.templates.adopt_modal.question_number_of, { current: activeIdx + 1, total: orderedQuestions.length })
      : tx(t.templates.adopt_modal.persona_layout_continue_remaining, { count: unansweredCount });

  // Footer — per-cap dim toggle, prev / next / done. One full-width row; the
  // shell wraps it in its pinned footer band.
  const footer = (
    <div className="flex items-center gap-2 w-full">
      {/* Dim toggle — only when the parent wired it. Disabling the dim
          skips this capability's bound questions (filtered out upstream)
          and dims the petal. Re-enabling restores. */}
      {onToggleDim && (
        <Button
          type="button"
          onClick={() => onToggleDim(isDimActive === false)}
          variant={isDimActive === false ? 'accent' : 'ghost'}
          tone={isDimActive === false ? 'highlight' : undefined}
          size="xs"
          tooltip={
            isDimActive === false
              ? t.templates.adopt_modal.persona_layout_dim_reenable
              : t.templates.adopt_modal.persona_layout_dim_disable_title
          }
          icon={<Power className="w-3 h-3" />}
        >
          {isDimActive === false ? t.templates.adopt_modal.persona_layout_dim_disabled : t.templates.adopt_modal.persona_layout_dim_disable}
        </Button>
      )}
      <Button
        type="button"
        onClick={goPrev}
        disabled={activeIdx === 0}
        variant="ghost"
        size="sm"
        icon={<ChevronLeft className="w-3.5 h-3.5" />}
      >
        {t.templates.adopt_modal.previous}
      </Button>

      <div className="flex-1 text-center">
        {allAnswered ? (
          <span className="typo-caption text-status-success inline-flex items-center gap-1.5">
            <Check className="w-3.5 h-3.5" />
            {t.templates.adopt_modal.persona_layout_dim_all_answered}
          </span>
        ) : (
          <span className="typo-caption text-foreground">
            {tx(t.templates.adopt_modal.persona_layout_continue_remaining, { count: unansweredCount })}
          </span>
        )}
      </div>

      {activeIdx < orderedQuestions.length - 1 ? (
        <Button
          type="button"
          onClick={goNext}
          variant="ghost"
          size="sm"
          iconRight={<ChevronRight className="w-3.5 h-3.5" />}
        >
          {t.templates.adopt_modal.next}
        </Button>
      ) : (
        <Button
          type="button"
          onClick={onClose}
          variant="accent"
          tone="highlight"
          size="sm"
          iconRight={<Check className="w-3.5 h-3.5" />}
        >
          {t.templates.adopt_modal.persona_layout_dim_done}
        </Button>
      )}
    </div>
  );

  // Gold-standard petal modal: the shared ComposerPickerShell carries the
  // dim's identity (accent bar, tinted border + glow, tinted icon chip) AND
  // gives the editor real app-level space (portaled, centered, scroll-bounded)
  // instead of the old cramped inline overlay on the Sigil.
  return (
    <ComposerPickerShell
      open
      onClose={onClose}
      title={dimLabel}
      subtitle={subtitle}
      icon={<DimIcon className="w-5 h-5" />}
      accentColor={dimColor}
      size="lg"
      solid
      footer={footer}
    >
      <div className="px-8 py-5">
        <QuestionnaireHeroQuestion
          question={activeQuestion}
          answer={answer}
          options={options}
          isStackable={stackable}
          isBlocked={isBlocked}
          isAutoDetected={isAutoDetected}
          onAnswerUpdated={onAnswerUpdated}
          onAddCredential={onAddCredential}
          filteredOptions={filteredOptions?.[activeQuestion.id]}
          dynamicState={dynamicOptions?.[activeQuestion.id]}
          onRetryDynamic={onRetryDynamic}
          useCaseTitleById={useCaseTitleById}
        />
      </div>
    </ComposerPickerShell>
  );
}
