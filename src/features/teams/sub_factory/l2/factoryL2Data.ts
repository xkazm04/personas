// Data layer for the Factory's SECOND LEVEL (the per-project tabs).
//
// Everything here is fetched LOCALLY (direct APIs + local state), never through
// the systemStore fetchers — those write global `contexts` / `contextGroups` /
// `kpis` arrays that the Dev Tools modules (the dual-run originals) also read,
// and the Factory must not clobber another module's active-project state.
import { useCallback, useEffect, useMemo, useState } from 'react';

import { getProject, listContextGroups, listContexts, listGoals } from '@/api/devTools/devTools';
import { listKpis } from '@/api/devTools/kpis';
import type { DevContext } from '@/lib/bindings/DevContext';
import type { DevContextGroup } from '@/lib/bindings/DevContextGroup';
import type { DevKpi } from '@/lib/bindings/DevKpi';
import type { DevProject } from '@/lib/bindings/DevProject';
import {
  buildKpiStatusByContext,
  type ContextKpiStatus,
} from '@/features/plugins/dev-tools/sub_context/contextKpiStatus';
import { useContextRuntime, type ContextRuntime } from '@/features/plugins/dev-tools/sub_context/useContextRuntime';
import { useUseCases, type UseCasesState } from '@/features/plugins/dev-tools/sub_context/useUseCases';
import { silentCatch } from '@/lib/silentCatch';

/** Parse a JSON string-array column tolerantly (contexts store file_paths as JSON). */
export function parseStringArray(raw: string | null | undefined): string[] {
  if (!raw) return [];
  try {
    const v = JSON.parse(raw) as unknown;
    return Array.isArray(v) ? v.filter((x): x is string => typeof x === 'string') : [];
  } catch {
    return [];
  }
}

export interface FactoryL2Data {
  /** The raw dev project (credential bindings live here). Null while loading. */
  project: DevProject | null;
  groups: DevContextGroup[];
  contexts: DevContext[];
  /** All non-archived KPIs of the project (any status). */
  kpis: DevKpi[];
  useCaseState: UseCasesState;
  runtime: ContextRuntime;
  kpiStatusByContext: Map<string, ContextKpiStatus>;
  /** contextId → number of active use cases slicing it. */
  featureCountByContext: Map<string, number>;
  /** contextId → number of goals attached (goal.context_id). */
  goalCountByContext: Map<string, number>;
  /** The goals read rejected: goalCountByContext is empty because nothing was read, not because there are no goals. */
  goalsFailed: boolean;
  /** The KPI read rejected: kpis/proposals are empty because nothing was read. */
  kpisFailed: boolean;
  /** contextId → its PROPOSED KPIs (status='proposed', context-scoped). */
  proposalsByContext: Map<string, DevKpi[]>;
  /** Proposed KPIs with no context_id — invisible on cards, counted in the toolbar. */
  unassignedProposals: DevKpi[];
  loading: boolean;
  /** The groups/contexts read rejected: `contexts` is empty (or the last good
   *  read) because nothing was read, not because the project was never
   *  scanned. Cleared by the next successful read. */
  mapFailed: boolean;
  reloadKpis: () => void;
  /** Re-fetch groups + contexts (after a context scan completes). */
  reloadMap: () => void;
  /** True when the project has an LLM tracker / monitoring connector bound. */
  llmWired: boolean;
  monitoringWired: boolean;
}

export function useFactoryL2Data(projectId: string): FactoryL2Data {
  const [project, setProject] = useState<DevProject | null>(null);
  const [groups, setGroups] = useState<DevContextGroup[]>([]);
  const [contexts, setContexts] = useState<DevContext[]>([]);
  const [kpis, setKpis] = useState<DevKpi[]>([]);
  const [kpisFailed, setKpisFailed] = useState(false);
  const [loading, setLoading] = useState(true);
  const [mapFailed, setMapFailed] = useState(false);
  const [kpiNonce, setKpiNonce] = useState(0);
  const [mapNonce, setMapNonce] = useState(0);

  const useCaseState = useUseCases(projectId);

  useEffect(() => {
    setProject(null);
  }, [projectId]);

  useEffect(() => {
    let alive = true;
    setLoading(true);
    // One project + its groups/contexts — never the fleet list just to `find`.
    // The project row is independent of the map so the foundry strip can wire
    // as soon as that one row exists. A map reload keeps the current row
    // until the new one lands (law 1).
    void getProject(projectId)
      .then((p) => { if (alive) setProject(p); })
      .catch((e) => {
        silentCatch('factoryL2:project')(e);
        if (alive) setProject(null);
      });
    void Promise.all([listContextGroups(projectId), listContexts(projectId)])
      .then(([gs, cs]) => {
        if (!alive) return;
        setGroups(gs);
        setContexts(cs);
        setMapFailed(false);
        setLoading(false);
      })
      .catch((e) => {
        silentCatch('factoryL2:load')(e);
        // Rows already on screen stay (a failed reload is not an empty map);
        // the flag is what tells the surface the read failed.
        if (alive) { setMapFailed(true); setLoading(false); }
      });
    return () => { alive = false; };
  }, [projectId, mapNonce]);

  const reloadMap = useCallback(() => setMapNonce((n) => n + 1), []);

  useEffect(() => {
    let alive = true;
    void listKpis(projectId)
      .then((ks) => { if (alive) { setKpis(ks.filter((k) => k.status !== 'archived')); setKpisFailed(false); } })
      .catch((e) => {
        silentCatch('factoryL2:kpis')(e);
        if (alive) setKpisFailed(true);
      });
    return () => { alive = false; };
  }, [projectId, kpiNonce]);

  const reloadKpis = useCallback(() => setKpiNonce((n) => n + 1), []);

  const runtimeContexts = useMemo(
    () => contexts.map((c) => ({ id: c.id, filePaths: parseStringArray(c.file_paths) })),
    [contexts],
  );
  const runtime = useContextRuntime(project, useCaseState.useCases, runtimeContexts);

  const kpiStatusByContext = useMemo(() => buildKpiStatusByContext(kpis), [kpis]);

  const featureCountByContext = useMemo(() => {
    const m = new Map<string, number>();
    for (const uc of useCaseState.active) {
      for (const cid of uc.context_ids) m.set(cid, (m.get(cid) ?? 0) + 1);
    }
    return m;
  }, [useCaseState.active]);

  const [goalCountByContext, setGoalCountByContext] = useState<Map<string, number>>(new Map());
  const [goalsFailed, setGoalsFailed] = useState(false);
  useEffect(() => {
    let alive = true;
    void listGoals(projectId)
      .then((goals) => {
        if (!alive) return;
        const m = new Map<string, number>();
        for (const g of goals) {
          if (!g.context_id) continue;
          m.set(g.context_id, (m.get(g.context_id) ?? 0) + 1);
        }
        setGoalCountByContext(m);
        setGoalsFailed(false);
      })
      .catch((e) => {
        silentCatch('factoryL2:goals')(e);
        if (alive) setGoalsFailed(true);
      });
    return () => { alive = false; };
  }, [projectId]);

  const { proposalsByContext, unassignedProposals } = useMemo(() => {
    const byCtx = new Map<string, DevKpi[]>();
    const unassigned: DevKpi[] = [];
    for (const k of kpis) {
      if (k.status !== 'proposed') continue;
      if (k.context_id) {
        const list = byCtx.get(k.context_id);
        if (list) list.push(k);
        else byCtx.set(k.context_id, [k]);
      } else {
        unassigned.push(k);
      }
    }
    return { proposalsByContext: byCtx, unassignedProposals: unassigned };
  }, [kpis]);

  return {
    project,
    groups,
    contexts,
    kpis,
    useCaseState,
    runtime,
    kpiStatusByContext,
    featureCountByContext,
    goalCountByContext,
    goalsFailed,
    kpisFailed,
    proposalsByContext,
    unassignedProposals,
    loading,
    mapFailed,
    reloadKpis,
    reloadMap,
    llmWired: Boolean(project?.llm_tracking_credential_id),
    monitoringWired: Boolean(project?.monitoring_credential_id),
  };
}
