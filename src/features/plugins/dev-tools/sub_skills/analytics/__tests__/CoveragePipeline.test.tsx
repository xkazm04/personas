import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, waitFor } from '@testing-library/react';

(globalThis as Record<string, unknown>).__IPC_TOKEN = 'test-token';

import en from '@/i18n/locales/en.json';
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({ t: en, tx: (s: string) => s }),
}));

const api = vi.hoisted(() => ({
  listContexts: vi.fn(),
  memoryCoverage: vi.fn(),
  listMemoryNodes: vi.fn(),
  exportBacklogDigest: vi.fn(),
}));
vi.mock('@/api/devTools/devTools', () => api);
vi.mock('../../../constants/presetSkills', () => ({
  matchAgentsToContext: () => [],
  presetByAgentKey: () => undefined,
}));

import { CoveragePipeline } from '../CoveragePipeline';

const ctx = (id: string) => ({ id, name: id, project_id: 'p1' });

beforeEach(() => {
  vi.clearAllMocks();
  // Seven contexts: more than the five pre-selected rows.
  api.listContexts.mockResolvedValue(['a', 'b', 'c', 'd', 'e', 'f', 'g'].map(ctx));
});

function checked(): string[] {
  return screen
    .getAllByRole('checkbox')
    .filter((c) => (c as HTMLInputElement).checked)
    .map((c) => c.getAttribute('aria-label') ?? '')
    .sort();
}

describe('CoveragePipeline ranking', () => {
  it('ranks from the windowed per-context counts, not the 50 newest nodes', async () => {
    api.memoryCoverage.mockResolvedValue({
      contexts: 7, covered: 3, windowDays: 30, unanchored: 0,
      perContext: [
        { contextId: 'a', freshNodes: 30 },
        { contextId: 'b', freshNodes: 2 },
        { contextId: 'c', freshNodes: 1 },
      ],
    });
    render(<CoveragePipeline projectId="p1" busy={false} onDispatch={vi.fn()} />);
    await waitFor(() => expect(screen.getAllByRole('checkbox')).toHaveLength(7));
    // The four uncovered contexts plus the least-covered one.
    expect(checked()).toEqual(['c', 'd', 'e', 'f', 'g']);
    expect(api.listMemoryNodes).not.toHaveBeenCalled();
  });

  it('a failed coverage read pre-selects nothing and says so', async () => {
    api.memoryCoverage.mockRejectedValue(new Error('db locked'));
    render(<CoveragePipeline projectId="p1" busy={false} onDispatch={vi.fn()} />);
    await waitFor(() => expect(screen.getAllByRole('checkbox')).toHaveLength(7));
    expect(checked()).toEqual([]);
    expect(screen.getByRole('alert')).toBeTruthy();
  });
});
