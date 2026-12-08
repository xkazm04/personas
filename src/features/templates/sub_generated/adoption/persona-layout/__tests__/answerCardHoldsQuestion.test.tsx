import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';
import type { ReactNode } from 'react';

import en from '@/i18n/locales/en.json';
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({
    t: en,
    tx: (s: string, vars: Record<string, unknown> = {}) =>
      s.replace(/\{(\w+)\}/g, (_m, k: string) => String(vars[k] ?? '')),
  }),
}));
// The shell is a portalled modal frame; the card's own logic is what is under test.
vi.mock('@/features/agents/sub_glyph/commandPanel/composer/ComposerPickerShell', () => ({
  ComposerPickerShell: ({ subtitle, children, footer }: { subtitle?: ReactNode; children: ReactNode; footer?: ReactNode }) => (
    <div>
      <div data-testid="subtitle">{subtitle}</div>
      {children}
      {footer}
    </div>
  ),
}));
vi.mock('../../questionnaire/QuestionnaireHeroQuestion', () => ({
  QuestionnaireHeroQuestion: ({ question, answer }: { question: { id: string }; answer: string }) => (
    <div data-testid="hero" data-question={question.id} data-answer={answer} />
  ),
}));

import { AdoptionAnswerCard } from '../AdoptionAnswerCard';
import type { TransformQuestionResponse } from '@/api/templates/n8nTransform';

const q = (id: string, type: TransformQuestionResponse['type'] = 'text'): TransformQuestionResponse => ({
  id, question: `Question ${id}?`, type, category: 'quality', dimension: 'error',
});

function renderCard(questions: TransformQuestionResponse[], userAnswers: Record<string, string>) {
  const props = {
    dim: 'error' as const,
    questions,
    userAnswers,
    autoDetectedIds: new Set<string>(),
    blockedQuestionIds: new Set<string>(),
    onAnswerUpdated: vi.fn(),
    onClose: vi.fn(),
    pinnedQuestionId: null,
  };
  const view = render(<AdoptionAnswerCard {...props} />);
  return {
    ...view,
    answer: (answers: Record<string, string>) => view.rerender(<AdoptionAnswerCard {...props} userAnswers={answers} />),
  };
}

const shown = () => screen.getByTestId('hero').getAttribute('data-question');

describe('AdoptionAnswerCard holds the question the user is answering', () => {
  const questions = [q('q1'), q('q2')];

  it('lands on the first unanswered question when the dim opens', () => {
    renderCard([q('q1'), q('q2'), q('q3')], { q1: 'already' });
    expect(shown()).toBe('q2');
  });

  it('typing the first character keeps the same question under the cursor', () => {
    const card = renderCard(questions, {});
    expect(shown()).toBe('q1');
    card.answer({ q1: 'a' });
    expect(shown()).toBe('q1');
    expect(screen.getByTestId('hero').getAttribute('data-answer')).toBe('a');
  });

  it('clearing an answer does not change which question is shown', () => {
    // Opens on q2 (q1 already answered, so it sorts last); Next reaches q1.
    const card = renderCard(questions, { q1: 'x' });
    expect(shown()).toBe('q2');
    fireEvent.click(screen.getByText(en.templates.adopt_modal.next));
    expect(shown()).toBe('q1');
    card.answer({ q1: '' });
    expect(shown()).toBe('q1');
  });

  it('a select pick stays on the picked question (no accidental auto-advance)', () => {
    const card = renderCard([q('s1', 'select'), q('s2', 'select')], {});
    card.answer({ s1: 'Option A' });
    expect(shown()).toBe('s1');
  });

  it('a new question set re-sorts and lands on its first unanswered question', () => {
    const card = renderCard(questions, {});
    card.answer({ q1: 'a' });
    card.rerender(
      <AdoptionAnswerCard
        dim="error" questions={[q('q1'), q('q2'), q('q3')]} userAnswers={{ q1: 'a' }}
        autoDetectedIds={new Set()} blockedQuestionIds={new Set()}
        onAnswerUpdated={vi.fn()} onClose={vi.fn()} pinnedQuestionId={null}
      />,
    );
    expect(shown()).toBe('q2');
  });

  it('Next and the "n of m" subtitle follow the order frozen when the dim opened', () => {
    const card = renderCard(questions, {});
    card.answer({ q1: 'a' });
    expect(screen.getByTestId('subtitle').textContent).toContain('1');
    fireEvent.click(screen.getByText(en.templates.adopt_modal.next));
    expect(shown()).toBe('q2');
    expect(screen.getByTestId('subtitle').textContent).toContain('2');
  });
});
