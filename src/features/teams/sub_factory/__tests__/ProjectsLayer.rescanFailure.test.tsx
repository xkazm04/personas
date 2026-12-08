// A failed project rescan on a POPULATED wall used to be silent: the hook
// captured the error, but the page only read it when there were zero
// passports, so the old rows stayed under a fresh-looking "scanned" stamp.
// Drives the REAL usePassportData into the REAL ProjectsLayer; IPC and the
// heavy wall children are mocked.
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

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
  getProjectFavicon: vi.fn().mockResolvedValue(null),
}));
vi.mock('@/api/vault/credentials', () => ({ listCredentials: vi.fn().mockResolvedValue([]) }));
vi.mock('@/api/devTools/milestones', () => ({ projectWallSummary: vi.fn().mockResolvedValue([]) }));
vi.mock('../passport/passportHistory', () => ({ recordSnapshot: vi.fn() }));
vi.mock('../passport/useAutoRescanOnFleetExit', () => ({ useAutoRescanOnFleetExit: () => {} }));
vi.mock('../passport/improve/useImproveEngine', () => ({ useImproveEngine: () => ({}) }));
vi.mock('../factoryData', () => ({ useFactoryData: () => ({ projects: [] }) }));
vi.mock('../passport', () => ({ ProjectsPassportWall: () => null }));

/** The Atlas stand-in lists the slugs it was handed and exposes a project rescan. */
vi.mock('../passport/atlas/PassportAtlas', () => ({
  PassportAtlas: ({ passports, onRescanProject }: { passports: { identity: { slug: string } }[]; onRescanProject: (id: string) => Promise<unknown> }) => (
    <div>
      {passports.map((p) => <span key={p.identity.slug} data-testid="atlas-row">{p.identity.slug}</span>)}
      <button type="button" data-testid="atlas-rescan" onClick={() => void onRescanProject('alpha')}>rescan</button>
    </div>
  ),
}));

import * as devTools from '@/api/devTools/devTools';
import { LOCAL } from '../useFactoryWords';
import { ProjectsLayer } from '../ProjectsLayer';

const project = { id: 'alpha', name: 'alpha', kind: 'code', root_path: null, standards_config: null, data_links: null };
const meta = {
  project_id: 'alpha', name: 'alpha', root_path: null, github_url: null, summary: null,
  tech_layers: [], keywords: [], api_surface: [], db_tables: [], context_count: 0, active_goal_count: 0,
};
// The build reads only the fields above from the generated binding types.
const map = { projects: [meta], relations: [], generated_at: '2026-12-01T00:00:00Z' };

afterEach(cleanup);

describe('ProjectsLayer: a failed rescan on a populated wall', () => {
  it('shows a failure notice while the old rows stay, and clears it after a good build', async () => {
    vi.mocked(devTools.listProjects).mockResolvedValue([project] as never);
    vi.mocked(devTools.getCrossProjectMetadata).mockResolvedValue(map as never);
    vi.mocked(devTools.generateCrossProjectMetadata).mockRejectedValue(new Error('scan worker crashed'));

    render(<ProjectsLayer onOpen={() => {}} />);
    await waitFor(() => expect(screen.getAllByTestId('atlas-row').map((e) => e.textContent)).toEqual(['alpha']));
    expect(screen.queryByTestId('factory-rescan-failed')).toBeNull();

    await act(async () => { fireEvent.click(screen.getByTestId('atlas-rescan')); });
    const notice = await screen.findByTestId('factory-rescan-failed');
    expect(notice.textContent).toContain(LOCAL.rescanFailed);
    // The last readings stay on screen; the zero-passport failure state is not used.
    expect(screen.getAllByTestId('atlas-row').map((e) => e.textContent)).toEqual(['alpha']);
    expect(screen.queryByText(LOCAL.passportsFailed)).toBeNull();

    // Retry re-derives; a successful publish clears the notice.
    await act(async () => { fireEvent.click(screen.getByTestId('factory-rescan-retry')); });
    await waitFor(() => expect(screen.queryByTestId('factory-rescan-failed')).toBeNull());
    expect(screen.getAllByTestId('atlas-row').map((e) => e.textContent)).toEqual(['alpha']);
  });
});
