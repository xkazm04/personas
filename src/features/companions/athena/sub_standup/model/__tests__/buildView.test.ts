import { describe, expect, it } from 'vitest';

import type { Standup } from '@/lib/bindings/Standup';
import { applyPatch, buildFixture } from '../../fixture/standupFixture';
import { buildView } from '../buildView';
import { pickPatch, typedPatch } from '../patch';

const view = (s: Parameters<typeof buildFixture>[0]) => buildView(buildFixture(s));

describe('buildView: the three lives', () => {
  it('decide: groups in B/1 order, every edge present, counts derived from row states', () => {
    const v = view('decide');
    expect(v.life).toBe('decide');
    expect(v.groups.map((g) => g.id)).toEqual(['decide', 'agents', 'waits', 'blank', 'filler', 'refused']);
    expect(v.counts).toEqual({ waits: 5, proposed: 8, decided: 2, running: 0, refused: 1 });
    // no proposal -> the operator types it
    expect(v.rows.find((r) => r.key === 'i-b1')).toMatchObject({ group: 'blank', state: 'blank' });
    // refused (a headless master holds it) carries its reason
    expect(v.rows.find((r) => r.key === 'i-r1')).toMatchObject({ group: 'refused', state: 'refused' });
    expect(v.rows.find((r) => r.key === 'i-r1')?.refusal).toMatch(/headless/);
    // agent changes are decided like directions, labelled by their verb
    expect(v.rows.find((r) => r.key === 'i-a1')).toMatchObject({ kind: 'agent', agentVerb: 'create', state: 'proposed' });
    // the since-last strip comes from the report
    expect(v.sinceLast).toMatchObject({ moved: 10, projects: 2, parked: 5 });
  });

  it('decide: a proposed row only ever draws dashed (proposed) blocks; a decided one solid', () => {
    const v = view('decide');
    const kp = v.rows.find((r) => r.key === 'i-kp')!;
    expect(kp.state).toBe('decided');
    expect(new Set(kp.blocks.map((b) => b.tone))).toEqual(new Set(['decided']));
  });

  it('armed: rows behind the clock are done, rows across it run, and none stay proposed', () => {
    const v = view('armed');
    expect(v.life).toBe('armed');
    const states = new Set(v.rows.filter((r) => r.kind === 'direction').map((r) => r.state));
    expect(states.has('running')).toBe(true);
    expect(states.has('done')).toBe(true);
    expect(v.counts.running).toBeGreaterThan(0);
    const tones = new Set(v.rows.flatMap((r) => r.blocks.map((b) => b.tone)));
    expect(tones.has('proposed')).toBe(false);
    expect(v.machine.laneBlocks.some((b) => b.tone === 'running')).toBe(true);
    // the night window starts where the plan was armed, so the clock walks right of it
    expect(v.night.from).toBe(v.past.to);
    expect(v.nowMs).toBeGreaterThan(v.night.from);
  });

  it('return: the report is the since-last strip and the night acts land on the night axis', () => {
    const v = view('return');
    expect(v.life).toBe('return');
    expect(v.sinceLast).toMatchObject({ moved: 6, created: ['App Master CastleControl'] });
    const cc = v.rows.find((r) => r.key === 'i-cc')!;
    expect(cc.nightMarks.length).toBeGreaterThan(0);
    expect(cc.nightMarks.every((m) => m.pos >= 0 && m.pos <= 1)).toBe(true);
  });

  it('no standup: an honest empty view', () => {
    const v = buildView({ ...buildFixture('decide'), standup: null });
    expect(v.life).toBe('none');
    expect(v.rows).toEqual([]);
    expect(v.sinceLast).toBeNull();
  });
});

describe('patches', () => {
  it('pick sends the proposal text as accepted; typed text as edited; apply keeps absent fields', () => {
    const fx = buildFixture('decide');
    const row = buildView(fx).rows.find((r) => r.key === 'i-cc')!;
    const pick = pickPatch(row, 1)!;
    expect(pick).toEqual({ id: 'i-cc', state: 'accepted', chosen: row.proposals[1]!.text });
    expect(typedPatch(row, '   ')).toBeNull();
    const next = applyPatch(fx.standup!, pick);
    const item = next.plan.items.find((i) => i.id === 'i-cc')!;
    expect(item).toMatchObject({ state: 'accepted', chosen: row.proposals[1]!.text, window: 'night', priority: 1 });
    const after = buildView({ ...fx, standup: next }).rows.find((r) => r.key === 'i-cc')!;
    expect(after).toMatchObject({ state: 'decided', chosenIndex: 1 });
  });
});

describe('deleted projects', () => {
  it('once the project list is known, a card or ask of an unregistered project is not drawn', () => {
    const fx = buildFixture('return');
    const { castlecontrol: _gone, ...rest } = fx.projectNames;
    const shown = buildView({ ...fx, projectNames: rest, projectsKnown: true });
    expect(shown.rows.some((r) => r.projectId === 'castlecontrol')).toBe(false);
    expect(shown.rows.some((r) => r.key === 'i-a1')).toBe(true); // a project-less agent card stays
    // while the list is still loading, nothing is hidden
    const loading = buildView({ ...fx, projectNames: rest, projectsKnown: false });
    expect(loading.rows.some((r) => r.projectId === 'castlecontrol')).toBe(true);
  });
});

/** A standup as `standup_current` answers it on live data (no fixture). */
function wire(status: Standup['status'], over: Partial<Standup> = {}): Standup {
  return {
    id: 'stu_2', revision: 1, status, deviceId: 'dev-1', openedAt: 1_000, armedAt: status === 'draft' ? undefined : 2_000,
    plan: { items: [{
      id: 'sti_1', kind: 'direction', projectId: 'p1', deviceId: 'dev-1', state: 'accepted', window: 'night', priority: 0,
      proposals: [{ id: 'a', text: 'ship', rationale: 'r', recommended: true }], chosen: 'ship', evidence: '',
    }] },
    awayRules: { delegate: [], park: [], pushTargets: [] },
    report: {
      sinceMs: 2_000,
      projects: [{
        projectId: 'p1', moved: [{ sha: 'abc', summary: 'fix: one' }], running: 1,
        parked: [{ eventId: 'sev_1', summary: 'Parked for you: drop_table (schema)', options: ['Approve', 'Reject'] }],
        nextDecide: 'Decide: Parked for you: drop_table (schema)',
      }],
      createdAgents: [],
    },
    ...over,
  };
}

const live = (standup: Standup) => buildView({
  standup, events: [], forecast: [], utilization: [], projectNames: { p1: 'alpha' }, projectsKnown: true,
  personaNames: {}, history: {}, refusals: {}, nowMs: 10_000,
});

describe('buildView: a wire-shaped standup with the live report', () => {
  it('armed with a report is the return life: a waits row, the since line, moved and running from the fleet', () => {
    const v = live(wire('armed'));
    expect(v.life).toBe('return');
    expect(v.rows.find((r) => r.state === 'waits')).toMatchObject({ key: 'ask:sev_1', group: 'waits', itemId: 'sti_1' });
    expect(v.sinceLast).toMatchObject({ sinceMs: 2_000, moved: 1, parked: 1, running: 1 });
    expect(v.rows.find((r) => r.key === 'sti_1')).toMatchObject({ moved: 1, state: 'running' });
  });

  it('a draft amendment carrying its armed parent\'s report keeps the since line and the waits row', () => {
    const v = live(wire('draft', { id: 'stu_3', revision: 2, parentId: 'stu_2' }));
    expect(v.life).toBe('decide');
    expect(v.sinceLast).toMatchObject({ parked: 1 });
    expect(v.rows.some((r) => r.state === 'waits')).toBe(true);
  });

  it('the last ended revision reads as the ended life with its final report, nothing editable', () => {
    const final = wire('armed').report;
    if (!final) throw new Error('wire() always carries a report');
    const v = live(wire('ended', { endedAt: 9_000, report: { ...final, createdAgents: [{ personaId: 'p-9', name: 'Triage', away: true }] } }));
    expect(v.life).toBe('ended');
    expect(v.sinceLast).toMatchObject({ moved: 1, parked: 1, created: ['Triage'] });
    expect(v.rows.find((r) => r.state === 'waits')).toMatchObject({ headline: 'Parked for you: drop_table (schema)' });
    expect(v.rows.find((r) => r.key === 'sti_1')).toMatchObject({ moved: 1, state: 'decided' });
  });

  it('armed with no report (the build failed) stays the armed life, with no since line', () => {
    const v = live(wire('armed', { report: undefined }));
    expect(v.life).toBe('armed');
    expect(v.sinceLast).toBeNull();
  });
});
