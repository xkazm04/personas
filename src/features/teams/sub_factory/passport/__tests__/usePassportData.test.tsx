import { describe, it, expect, vi, beforeEach } from 'vitest';
import { renderHook, act, waitFor } from '@testing-library/react';

/**
 * Regression pin for the stale-async defect in `usePassportData`'s
 * build()/publish() closure: FIVE independent callers (mount, telemetry
 * sweep, rescan, rescanProject, factory-process-complete listener) funnel
 * into one build→publish path with no generation token. `publish()`
 * unconditionally overwrote both the module cache and React state, so
 * whichever call finished LAST won — even if it started before an explicit
 * user-requested rescan. Fixed via a `createLatestWins()` token minted in
 * `build()`; `publish()` now drops the write if a newer build has since
 * started.
 *
 * This test drives the real mount-triggered build() and an explicit
 * rescan() concurrently, resolving the OLDER (mount) fetch after the NEWER
 * (rescan) one, and asserts the older result never lands.
 */
vi.mock('@/api/devTools/devTools', () => ({
  listProjects: vi.fn(),
  getCrossProjectMetadata: vi.fn(),
  generateCrossProjectMetadata: vi.fn(),
  listSkills: vi.fn().mockResolvedValue([]),
  listSkillsGlobal: vi.fn().mockResolvedValue([]),
  probeRepoEvidence: vi.fn().mockResolvedValue(null),
  scanSkillUsage: vi.fn().mockResolvedValue({ exhausted: false }),
  getSkillUsageOverview: vi.fn().mockResolvedValue([]),
  scanDocRot: vi.fn().mockResolvedValue(undefined),
  getDocRotOverview: vi.fn().mockResolvedValue([]),
  scanMemoryHealth: vi.fn().mockResolvedValue(undefined),
  getMemoryHealthOverview: vi.fn().mockResolvedValue([]),
}));
vi.mock('@/api/vault/credentials', () => ({
  listCredentials: vi.fn().mockResolvedValue([]),
}));
vi.mock('../passportHistory', () => ({
  recordSnapshot: vi.fn(),
}));

import * as devTools from '@/api/devTools/devTools';
import { recordSnapshot } from '../passportHistory';
import { usePassportData } from '../usePassportData';

const listProjectsMock = vi.mocked(devTools.listProjects);
const getCrossProjectMetadataMock = vi.mocked(devTools.getCrossProjectMetadata);
const generateCrossProjectMetadataMock = vi.mocked(devTools.generateCrossProjectMetadata);
const recordSnapshotMock = vi.mocked(recordSnapshot);

type Deferred<T> = { promise: Promise<T>; resolve: (v: T) => void };
function deferred<T>(): Deferred<T> {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => { resolve = r; });
  return { promise, resolve };
}

function metaMap(generatedAt: string) {
  return { projects: [], relations: [], generated_at: generatedAt } as unknown as ReturnType<
    typeof devTools.getCrossProjectMetadata
  > extends Promise<infer R> ? R : never;
}

describe('usePassportData — stale-build guard', () => {
  beforeEach(() => {
    listProjectsMock.mockReset();
    getCrossProjectMetadataMock.mockReset();
    generateCrossProjectMetadataMock.mockReset();
    recordSnapshotMock.mockReset();
  });

  it('discards the mount build when it resolves after an explicit rescan', async () => {
    const mountProjects = deferred<never[]>();
    const mountMeta = deferred<ReturnType<typeof metaMap>>();
    // Mount build: regen=false → listProjects() + getCrossProjectMetadata(), both slow.
    listProjectsMock.mockReturnValueOnce(mountProjects.promise as never);
    getCrossProjectMetadataMock.mockReturnValueOnce(mountMeta.promise as never);
    // Rescan build: regen=true → listProjects() + generateCrossProjectMetadata(), both fast.
    listProjectsMock.mockReturnValueOnce(Promise.resolve([]) as never);
    generateCrossProjectMetadataMock.mockReturnValueOnce(Promise.resolve(metaMap('rescan-gen')) as never);

    const { result } = renderHook(() => usePassportData());

    // Mount effect's build(false) is now in flight (awaiting the deferreds above).
    await waitFor(() => expect(listProjectsMock).toHaveBeenCalledTimes(1));

    // Fire an explicit user rescan while the mount build is still pending.
    act(() => {
      result.current.rescan();
    });

    await waitFor(() => expect(result.current.generatedAt).toBe('rescan-gen'));
    expect(result.current.rescanning).toBe(false);

    // The stale mount build finally resolves — it must NOT overwrite the
    // rescan's result.
    await act(async () => {
      mountProjects.resolve([]);
      mountMeta.resolve(metaMap('mount-gen'));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(result.current.generatedAt).toBe('rescan-gen');
    // The stale build must not append its readings to the readiness history
    // either: only the rescan's evidence-complete build records a snapshot.
    expect(recordSnapshotMock).toHaveBeenCalledTimes(1);
  });

  it('marks a project whose evidence probe REJECTS as unreadable and keeps it out of history', async () => {
    const project = (id: string) => ({ id, name: id, kind: 'code', root_path: `/repos/${id}`, standards_config: null, data_links: null });
    const meta = (id: string) => ({
      project_id: id, name: id, root_path: `/repos/${id}`, github_url: null, summary: null,
      tech_layers: ['typescript'], keywords: [], api_surface: [], db_tables: [], context_count: 10, active_goal_count: 0,
    });
    // The hook reads only the fields above; the generated binding types carry
    // many more that the derive never touches, so the fixture is asserted.
    const map = { projects: [meta('alpha'), meta('beta')], relations: [], generated_at: 'probe-gen' } as unknown as ReturnType<typeof metaMap>;
    const evidence = {
      scanned: true, has_tests: true, test_file_count: 30, ci_workflows: ['ci.yml'], package_scripts: [], frameworks: [],
      docs_file_count: 4, has_readme: true,
    };
    listProjectsMock.mockReturnValue(Promise.resolve([project('alpha'), project('beta')]) as never);
    getCrossProjectMetadataMock.mockReturnValue(Promise.resolve(map) as never);
    generateCrossProjectMetadataMock.mockReturnValue(Promise.resolve(map) as never);
    vi.mocked(devTools.probeRepoEvidence).mockImplementation(((root: string) =>
      root.endsWith('beta') ? Promise.reject(new Error('probe timed out')) : Promise.resolve(evidence)) as never);

    const { result } = renderHook(() => usePassportData());
    act(() => {
      result.current.rescan();
    });
    await waitFor(() => expect(result.current.generatedAt).toBe('probe-gen'));
    await waitFor(() => expect(result.current.measured).toBe(true));
    await waitFor(() => expect(result.current.rescanning).toBe(false));

    const bySlug = new Map(result.current.passports.map((p) => [p.identity.slug, p]));
    expect(bySlug.get('beta')?.repoUnreadable).toBe(true);
    expect(bySlug.get('alpha')?.repoUnreadable).toBeUndefined();
    expect(bySlug.get('alpha')?.productionReadiness.tests.level).toBe('substantial');

    // Every recorded snapshot holds the probed project and never the failed one.
    expect(recordSnapshotMock).toHaveBeenCalled();
    for (const [passports] of recordSnapshotMock.mock.calls) {
      const slugs = passports.map((p) => p.identity.slug);
      expect(slugs).toContain('alpha');
      expect(slugs).not.toContain('beta');
    }
    vi.mocked(devTools.probeRepoEvidence).mockReset();
    vi.mocked(devTools.probeRepoEvidence).mockResolvedValue(null);
  });

  it('renders an IPC AppError rejection as its message, not [object Object]', async () => {
    // invokeWithTimeout rejects with a serialized AppError OBJECT, never an Error.
    listProjectsMock.mockReturnValue(Promise.resolve([]) as never);
    generateCrossProjectMetadataMock.mockReturnValue(
      Promise.reject({ error: 'scan failed: repo unreadable', kind: 'Internal' }) as never,
    );
    const { result } = renderHook(() => usePassportData());
    act(() => {
      result.current.rescan();
    });
    await waitFor(() => expect(result.current.error).not.toBeNull());
    expect(result.current.error).toBe('scan failed: repo unreadable');
  });
});
