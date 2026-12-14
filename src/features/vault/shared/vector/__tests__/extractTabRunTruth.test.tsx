import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, act, waitFor, fireEvent } from '@testing-library/react';
import type { KnowledgeBase, KbExtractionSchema, KbExtractionRun } from '@/api/vault/database/vectorKb';
import { kbInferSchema, kbRunExtraction, kbListEntities, kbListExtractionRuns } from '@/api/vault/database/vectorKb';
import type { KbExtractionProgress } from '@/lib/bindings/KbExtractionProgress';
import { ExtractTab } from '../tabs/ExtractTab';

/**
 * A failed extraction run used to tell the user nothing true: an aborted run
 * never sent a terminal event (Run spun until the modal closed), and a run
 * whose every document failed finished "completed" over an empty table. The
 * backend now always ends a run with one terminal event and a ledger row;
 * these pin what the tab does with them.
 */

const listener: { current: ((p: KbExtractionProgress) => void) | null } = { current: null };
vi.mock('@/hooks/useTauriEvent', () => ({
  useTypedTauriEvent: (_name: string, handler: (p: KbExtractionProgress) => void) => { listener.current = handler; },
}));
vi.mock('@/api/vault/database/vectorKb', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/api/vault/database/vectorKb')>();
  return {
    ...actual,
    kbInferSchema: vi.fn(),
    kbRunExtraction: vi.fn(),
    kbListEntities: vi.fn(),
    kbListExtractionRuns: vi.fn(),
  };
});
vi.mock('@/lib/analytics', () => ({ trackInteraction: vi.fn() }));

const KB: KnowledgeBase = {
  id: 'kb-1', credentialId: 'cred-1', name: 'Test KB', description: null,
  embeddingModel: 'bge-small', embeddingDims: 384, chunkSize: 512, chunkOverlap: 64,
  documentCount: 3, chunkCount: 42, status: 'ready',
  createdAt: '2026-01-01T00:00:00Z', updatedAt: '2026-01-01T00:00:00Z',
};
const SCHEMA: KbExtractionSchema = {
  entities: [{ entityType: 'footing', description: 'a footing', fields: [] }],
};

function event(overrides: Partial<KbExtractionProgress>): KbExtractionProgress {
  return {
    runId: 'run-1', kbId: KB.id, status: 'running', documentsTotal: 3, documentsDone: 0,
    entitiesFound: 0, documentsFailed: 0, currentDocument: null, error: null, ...overrides,
  };
}

function run(overrides: Partial<KbExtractionRun>): KbExtractionRun {
  return {
    id: 'run-0', kbId: KB.id, schemaJson: '{}', status: 'completed', entityCount: 0,
    errorMessage: null, createdAt: '2026-01-01T00:00:00Z', completedAt: null, ...overrides,
  };
}

async function startRun() {
  render(<ExtractTab kb={KB} />);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Suggest a schema/i })); });
  const button = await screen.findByRole('button', { name: /Extract entities/i });
  await act(async () => { fireEvent.click(button); });
  await act(async () => { listener.current?.(event({ status: 'running', currentDocument: 'a' })); });
}

beforeEach(() => {
  vi.clearAllMocks();
  listener.current = null;
  vi.mocked(kbInferSchema).mockResolvedValue(SCHEMA);
  vi.mocked(kbRunExtraction).mockResolvedValue('run-1');
  vi.mocked(kbListEntities).mockResolvedValue([]);
  vi.mocked(kbListExtractionRuns).mockResolvedValue([]);
});

describe('ExtractTab - a run always ends in a state the user can read', () => {
  it('a terminal failed event clears the Run button loading state and shows the reason', async () => {
    await startRun();
    expect(screen.getByRole('button', { name: /Extracting/i }).getAttribute('aria-busy')).toBe('true');

    await act(async () => {
      listener.current?.(event({ status: 'failed', error: 'Extraction failed for all 3 document(s). Last error: claude CLI not found' }));
    });

    expect(screen.getByRole('button', { name: /Extract entities/i }).getAttribute('aria-busy')).not.toBe('true');
    expect(document.body.textContent).toContain('claude CLI not found');
  });

  it('a partially failed run says how many documents failed', async () => {
    await startRun();
    await act(async () => {
      listener.current?.(event({ status: 'completed', documentsDone: 3, documentsFailed: 1, entitiesFound: 4 }));
    });
    expect(screen.getByTestId('extract-partial-failure')).toBeTruthy();
  });

  it('a clean run shows no partial-failure line', async () => {
    await startRun();
    await act(async () => {
      listener.current?.(event({ status: 'completed', documentsDone: 3, entitiesFound: 4 }));
    });
    expect(screen.queryByTestId('extract-partial-failure')).toBeNull();
  });

  it('reopening the tab after a failed run shows the failure without re-running', async () => {
    vi.mocked(kbListExtractionRuns).mockResolvedValue([
      run({ id: 'run-2', status: 'failed', errorMessage: 'KB extraction run failed: database is locked' }),
      run({ id: 'run-1', status: 'completed' }),
    ]);
    render(<ExtractTab kb={KB} />);
    await waitFor(() => expect(document.body.textContent).toContain('database is locked'));
    expect(kbListExtractionRuns).toHaveBeenCalledWith(KB.id);
    expect(kbRunExtraction).not.toHaveBeenCalled();
  });

  it('a latest run that completed restores no error', async () => {
    vi.mocked(kbListExtractionRuns).mockResolvedValue([run({ status: 'completed' })]);
    render(<ExtractTab kb={KB} />);
    await waitFor(() => expect(kbListExtractionRuns).toHaveBeenCalled());
    expect(screen.queryByRole('alert')).toBeNull();
    expect(document.body.textContent).not.toContain('failed');
  });
});
