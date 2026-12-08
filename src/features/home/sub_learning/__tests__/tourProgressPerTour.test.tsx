import { describe, it, expect, beforeEach, vi } from 'vitest';
import { act, render, screen, cleanup, fireEvent } from '@testing-library/react';
import { create } from 'zustand';

import { useTourStore } from '@/stores/tourStore';
import { createTourSlice, getActiveTourSteps, type TourId, type TourSlice } from '@/stores/slices/system/tourSlice';
import HomeLearning from '../HomeLearning';

vi.mock('../useComposedTours', () => ({
  useComposedTours: () => ({
    entries: [],
    total: 0,
    loading: false,
    status: 'loaded',
    reload: vi.fn(),
    dismiss: vi.fn(),
  }),
}));

/**
 * Every Learning card used to be fed the ACTIVE tour's step map, so a tour paused at 2 steps
 * read as never started the moment another tour was opened - while pressing it resumed at
 * step 3. Each card now reads that tour's own saved steps.
 */
const A: TourId = 'templates-recipes';
const B: TourId = 'plugins-explorer';
const total = (id: TourId) => getActiveTourSteps(id).length;

function doSteps(id: TourId, n: number) {
  for (const s of getActiveTourSteps(id).slice(0, n)) useTourStore.getState().completeTourStep(s.id);
}

function progressText(id: TourId) {
  return screen.getByTestId(`learning-tour-progress-${id}`).textContent ?? '';
}

const realStartTour = useTourStore.getState().startTour;

describe('Home > Learning shows each tour its own progress', () => {
  beforeEach(() => {
    cleanup();
    localStorage.clear();
    useTourStore.setState({
      tourStepsByTour: {},
      tourStepCompleted: {},
      tourCompletionMap: {} as never,
      startTour: realStartTour,
    });
    act(() => {
      useTourStore.getState().resetTour(A);
      useTourStore.getState().resetTour(B);
    });
  });

  it('a paused tour keeps its count after another tour starts', () => {
    act(() => {
      useTourStore.getState().startTour(A);
      doSteps(A, 2);
      useTourStore.getState().dismissTour();
      useTourStore.getState().startTour(B);
      doSteps(B, 1);
    });
    render(<HomeLearning />);
    expect(progressText(A)).toContain(`2/${total(A)}`);
    expect(progressText(B)).toContain(`1/${total(B)}`);
  });

  it('completing a step in the active tour updates its card without a reload', () => {
    act(() => {
      useTourStore.getState().startTour(B);
      doSteps(B, 1);
    });
    render(<HomeLearning />);
    expect(progressText(B)).toContain(`1/${total(B)}`);
    act(() => {
      useTourStore.getState().completeTourStep(getActiveTourSteps(B)[1]!.id);
    });
    expect(progressText(B)).toContain(`2/${total(B)}`);
  });

  it('restarting a completed tour resets that tour only', () => {
    act(() => {
      useTourStore.getState().startTour(A);
      doSteps(A, 2);
      useTourStore.getState().startTour(B);
      useTourStore.getState().finishTour();
      useTourStore.getState().startTour(B);
    });
    render(<HomeLearning />);
    expect(progressText(A)).toContain(`2/${total(A)}`);
    expect(screen.queryByTestId(`learning-tour-progress-${B}`)).toBeNull();
  });

  it('the detail modal for a non-active tour matches its card', async () => {
    act(() => {
      useTourStore.getState().startTour(A);
      doSteps(A, 2);
      useTourStore.getState().startTour(B);
    });
    useTourStore.setState({ startTour: vi.fn() as never });
    render(<HomeLearning />);
    fireEvent.click(screen.getByTestId(`learning-tour-${A}`));
    const cta = await screen.findByTestId(`tour-modal-start-${A}`);
    expect(cta.textContent).toMatch(/continue/i);
  });

  it('hydrates every persisted tour, not just the active one', () => {
    act(() => {
      useTourStore.getState().startTour(A);
      doSteps(A, 2);
      useTourStore.getState().startTour(B);
      doSteps(B, 1);
    });
    // A fresh store built from what is now in localStorage (an app restart).
    const fresh = create<TourSlice>()((...a) => createTourSlice(...a));
    const byTour = fresh.getState().tourStepsByTour;
    const ownCount = (id: TourId) => getActiveTourSteps(id).filter((s) => byTour[id]?.[s.id]).length;
    expect(ownCount(A)).toBe(2);
    expect(ownCount(B)).toBe(1);
  });
});
