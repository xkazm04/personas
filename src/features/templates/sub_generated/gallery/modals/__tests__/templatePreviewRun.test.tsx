import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';

import type { PersonaDesignReview } from '@/lib/bindings/PersonaDesignReview';

// Bypass IPC token wait.
(globalThis as Record<string, unknown>).__IPC_TOKEN = 'test-token';

import en from '@/i18n/locales/en.json';
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({ t: en, tx: (s: string) => s }),
}));

// A real shipped v3 template, stored the way seedTemplates.ts stores it:
// `design_result` is the file's `payload`, verbatim.
import router from '../../../../../../../scripts/templates/productivity/router.json';
import { TemplatePreviewModal } from '../TemplatePreviewModal';

const review = (designResult: unknown): PersonaDesignReview =>
  ({
    id: 'r1',
    test_case_id: 'router',
    test_case_name: 'Router',
    instruction: 'Route webhooks',
    design_result: JSON.stringify(designResult),
    use_case_flows: null,
    test_run_id: 'seed-category-v1',
  }) as unknown as PersonaDesignReview;

describe('template preview run', () => {
  it('Run preview starts a preview for a shipped v3 template', () => {
    const onStartPreview = vi.fn();
    render(
      <TemplatePreviewModal isOpen onClose={vi.fn()} review={review(router.payload)} phase="idle" lines={[]}
        error={null} hasStarted={false} onStartPreview={onStartPreview} onRetryPreview={vi.fn()} />,
    );
    fireEvent.click(screen.getByRole('button', { name: en.templates.preview_modal.run_preview }));

    expect(onStartPreview).toHaveBeenCalledTimes(1);
    const [reviewId, name, draftJson] = onStartPreview.mock.calls[0] as [string, string, string];
    expect(reviewId).toBe('r1');
    expect(name).toBe('Router');
    // The stored payload goes to the backend untouched; Rust flattens it.
    const envelope = JSON.parse(draftJson) as { name: string; design_result: string };
    expect(envelope.name).toBe('Router');
    expect(JSON.parse(envelope.design_result)).toEqual(router.payload);
  });

  it('a preview the backend refused shows why instead of a silent ready', () => {
    render(
      <TemplatePreviewModal isOpen onClose={vi.fn()} review={review(router.payload)} phase="idle" lines={[]}
        error="Template preview: this design has no prompt to run" hasStarted onStartPreview={vi.fn()}
        onRetryPreview={vi.fn()} />,
    );
    expect(screen.getByRole('alert').textContent).toContain('no prompt to run');
  });
});
