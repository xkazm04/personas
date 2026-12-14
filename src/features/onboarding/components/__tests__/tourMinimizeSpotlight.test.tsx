import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, render, screen, fireEvent, waitFor, cleanup } from '@testing-library/react';

// Bypass IPC token wait.
(globalThis as Record<string, unknown>).__IPC_TOKEN = 'test-token';

vi.mock('../useTourNarration', () => ({
  useTourNarration: () => ({ available: false, status: 'idle', muted: false, toggleMute: vi.fn(), replay: vi.fn() }),
}));
vi.mock('../TourNarrationButton', () => ({ TourNarrationButton: () => null }));
vi.mock('../TourNarrativeDeck', () => ({ TourNarrativeDeck: () => null }));

import en from '@/i18n/locales/en.json';
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({ t: en, tx: (s: string) => s }),
}));

import { useTourStore } from '@/stores/tourStore';
import { useSystemStore } from '@/stores/systemStore';
import { getActiveTourSteps } from '@/stores/slices/system/tourSlice';
import GuidedTour from '../GuidedTour';
import TourSpotlight from '../TourSpotlight';

/**
 * Minimizing the tour (Escape or the minimize button) collapses the panel to a
 * side tab. The spotlight is mounted on its own (App.tsx overlay island), so
 * while "minimized" was GuidedTour's local state the 35% black overlay stayed
 * over the app the user had just asked to get back to.
 */
const TOUR = 'execution-observability' as const;

function startOnAnchoredStep() {
  const steps = getActiveTourSteps(TOUR);
  const anchorOf = (i: number) =>
    steps[i]!.highlightTestId ?? steps[i]!.subSteps.find((x) => x.highlightTestId)?.highlightTestId ?? null;
  const index = steps.findIndex((_, i) => anchorOf(i) !== null);
  expect(index).toBeGreaterThanOrEqual(0);
  const anchor = anchorOf(index)!;
  useTourStore.setState({
    tourActive: true,
    tourResumePending: false,
    tourMinimized: false,
    tourActiveTourId: TOUR,
    tourCurrentStepIndex: index,
    tourSubStepIndex: 0,
    tourHighlightTestId: anchor,
  });
  return anchor;
}

function renderTour(anchor: string) {
  return render(
    <>
      <div data-testid={anchor}>target</div>
      <GuidedTour />
      <TourSpotlight />
    </>,
  );
}

function persistedHasMinimized(): boolean {
  const raw = localStorage.getItem('guided-tour-state') ?? '';
  return raw.includes('inimized');
}

describe('a minimized tour does not dim the app', () => {
  beforeEach(() => {
    cleanup();
    localStorage.clear();
    useSystemStore.setState({ onboardingActive: false });
  });

  it('minimize button removes the spotlight; restore brings it back', async () => {
    const anchor = startOnAnchoredStep();
    renderTour(anchor);
    await waitFor(() => expect(screen.getByTestId('tour-spotlight')).toBeInTheDocument());

    fireEvent.click(screen.getByTestId('tour-panel-minimize'));
    expect(screen.getByTestId('tour-panel-minimized')).toBeInTheDocument();
    expect(screen.queryByTestId('tour-spotlight')).toBeNull();

    fireEvent.click(screen.getByTestId('tour-panel-minimized'));
    await waitFor(() => expect(screen.getByTestId('tour-spotlight')).toBeInTheDocument());
  });

  it('Escape behaves like the minimize button', async () => {
    const anchor = startOnAnchoredStep();
    renderTour(anchor);
    await waitFor(() => expect(screen.getByTestId('tour-spotlight')).toBeInTheDocument());

    // The handler sits on the panel root; a keydown from inside the panel bubbles to it.
    fireEvent.keyDown(screen.getByTestId('tour-panel-minimize'), { key: 'Escape' });
    expect(screen.getByTestId('tour-panel-minimized')).toBeInTheDocument();
    expect(screen.queryByTestId('tour-spotlight')).toBeNull();

    act(() => {
      useTourStore.getState().setTourMinimized(false);
    });
    await waitFor(() => expect(screen.getByTestId('tour-spotlight')).toBeInTheDocument());
  });

  it('starting a tour or dismissing clears the flag, and the flag is never persisted', () => {
    useTourStore.getState().setTourMinimized(true);
    useTourStore.getState().startTour(TOUR);
    expect(useTourStore.getState().tourMinimized).toBe(false);

    useTourStore.getState().setTourMinimized(true);
    useTourStore.getState().dismissTour();
    expect(useTourStore.getState().tourMinimized).toBe(false);

    useTourStore.getState().startTour(TOUR);
    useTourStore.getState().setTourMinimized(true);
    useTourStore.getState().finishTour();
    expect(useTourStore.getState().tourMinimized).toBe(false);
    expect(persistedHasMinimized()).toBe(false);
  });
});
