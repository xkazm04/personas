/**
 * A toast raised from inside a portal modal (a failed save, a `toastCatch`) must
 * paint above the modal's backdrop. At `z-50` the stack sat under every portal
 * modal (10000 + depth * 10) and expired there unseen.
 *
 * jsdom does not paint and has no Tailwind stylesheet, so this compares the
 * inline z-index both sides set - which is exactly where both tiers live now.
 */
import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, act, cleanup } from '@testing-library/react';

vi.mock('@/i18n/useTranslation', async () => {
  const common = (await import('@/i18n/section-locales/en/common.json')).default;
  return {
    // INVARIANT for the cast: the JSON is what the generated proxy is built from.
    useTranslation: () => ({ t: { common } as never, tx: (s: string) => s }),
  };
});
vi.mock('@/i18n/useTranslatedError', () => ({
  resolveErrorTranslated: () => ({ message: '', category: 'unclassified' }),
  friendlySeverityTranslated: (_t: unknown, s: string) => s,
}));

import { ToastContainer } from '../ToastContainer';
import { useToastStore } from '@/stores/toastStore';
import { BaseModal, Z_INDEX_PORTAL_BASE, Z_INDEX_PER_DEPTH } from '@/lib/ui/BaseModal';
import { ModalStackProvider } from '@/lib/ui/ModalStackContext';

function zOf(el: Element | null): number {
  const value = (el as HTMLElement | null)?.style.zIndex ?? '';
  return value === '' ? Number.NaN : Number(value);
}

function toastStack(): HTMLElement {
  const dismiss = screen.getByRole('button', { name: 'Dismiss notification' });
  const stack = dismiss.closest('[aria-relevant="additions removals"]');
  if (!(stack instanceof HTMLElement)) throw new Error('toast stack not found');
  return stack;
}

afterEach(() => {
  cleanup();
  act(() => { useToastStore.setState({ toasts: [] }); });
});

describe('toast stack above portal modals', () => {
  it('paints above nested portal modals, and a dismiss click does not close them', () => {
    const outerClose = vi.fn();
    const innerClose = vi.fn();
    render(
      <ModalStackProvider>
        <BaseModal isOpen onClose={outerClose} titleId="outer" portal>
          <h2 id="outer">Outer</h2>
          <button type="button">Outer action</button>
        </BaseModal>
        <BaseModal isOpen onClose={innerClose} titleId="inner" portal>
          <h2 id="inner">Inner</h2>
          <button type="button">Inner action</button>
        </BaseModal>
        <ToastContainer />
      </ModalStackProvider>,
    );
    act(() => { useToastStore.getState().addToast('Unsaved', 'error'); });

    const overlays = screen.getAllByRole('dialog').map((d) => zOf(d.parentElement));
    expect(overlays.every((z) => z >= Z_INDEX_PORTAL_BASE)).toBe(true);
    const topModal = Math.max(...overlays);

    const toastZ = zOf(toastStack());
    expect(toastZ).toBeGreaterThan(topModal);
    // Headroom for several more nested depths, not just the two open here.
    expect(toastZ).toBeGreaterThan(Z_INDEX_PORTAL_BASE + 10 * Z_INDEX_PER_DEPTH);

    fireEvent.click(screen.getByRole('button', { name: 'Dismiss notification' }));
    expect(useToastStore.getState().toasts).toHaveLength(0);
    expect(outerClose).not.toHaveBeenCalled();
    expect(innerClose).not.toHaveBeenCalled();
  });

  it('keeps the stack position classes when no modal is open', () => {
    render(<ToastContainer />);
    act(() => { useToastStore.getState().addToast('Saved', 'success'); });
    const stack = toastStack();
    expect(stack.className).toContain('fixed bottom-4 right-4');
    expect(stack.className).toContain('pointer-events-none');
  });
});
