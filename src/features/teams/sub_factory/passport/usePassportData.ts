// Live passport data for the project-readiness Wall. Joins each dev_tools
// project (DevProject row) with the cross-project-metadata scan output and
// derives an App Readiness Passport per project. `rescan()` re-runs the scan
// (dev_tools_generate_cross_project_metadata) and re-derives — that scan IS the
// passport-data gatherer. `reload()` re-derives from the cached scan + fresh
// project rows (used after a Tier-0 config write — no need to re-scan).
import { useCallback, useEffect, useRef, useState } from 'react';

import { listProjects, getCrossProjectMetadata, generateCrossProjectMetadata, listSkills, listSkillsGlobal, probeRepoEvidence, scanSkillUsage, getSkillUsageOverview, scanDocRot, getDocRotOverview, scanMemoryHealth, getMemoryHealthOverview, type RepoEvidence, type SkillUsageRow, type DocRotRow, type MemoryHealthRow } from '@/api/devTools/devTools';
import { listCredentials } from '@/api/vault/credentials';
import { mapWithConcurrency } from '@/lib/concurrency';
import { codeProjectsOnly } from '@/lib/devProjectKind';
import { extractMessage, silentCatch } from '@/lib/silentCatch';
import { createLatestWins } from '@/stores/util/latestWins';
import type { DevProject } from '@/lib/bindings/DevProject';
import { derivePassportFromMetadata, derivePassportSkeleton } from './passportDerive';
import { recordSnapshot } from './passportHistory';
import { sortByNameAsc, type AppPassport, type DocRotRollup } from './passportModel';
import type { ImproveRaw } from './improve/ImproveContext';

interface PassportData {
  passports: AppPassport[];
  /** Raw DevProject + scan metadata per project id — backs the improve engine. */
  rawByProject: Map<string, ImproveRaw>;
  loading: boolean;
  error: string | null;
  /** ISO timestamp of the scan the passports were derived from. */
  generatedAt: string | null;
  /** True once the passports on screen are MEASURED: the evidence-complete
   *  publish (or a cache of one). The skeleton, phase-0 and phase-1 publishes
   *  are interim estimates that later publishes correct, so a surface that
   *  renders verdicts (state colour, blocker counts, scores) waits for this
   *  rather than showing a verdict it will retract a second later. */
  measured: boolean;
  rescanning: boolean;
  /** Project id currently in a scoped rescan (null when idle). */
  rescanningProject: string | null;
  /** Re-run the cross-project scan and re-derive every passport. */
  rescan: () => void;
  /** Scoped rescan: re-aggregate ONE project, carry the rest from cache. */
  rescanProject: (projectId: string) => Promise<unknown>;
  /** Re-fetch project rows + re-derive from the cached scan (post config write). */
  reload: () => void;
}

const EMPTY = new Map<string, ImproveRaw>();

/** Support-connector serviceType → the incoming channel type it represents.
 *  Unknown serviceTypes fall through to their raw name (honest, not hidden). */
const SUPPORT_CHANNEL: Record<string, string> = {
  discord: 'Discord',
  gmail: 'Email',
  microsoft_outlook: 'Email',
  smtp: 'Email',
  imap: 'Email',
};

/** Parse the `data_links` JSON column (array of dev_project ids). Tolerant —
 *  malformed content reads as no links, never a crash. Shared with the
 *  Data-analysis cell's link picker. */
export function parseDataLinkIds(raw: string | null | undefined): string[] {
  if (!raw) return [];
  try {
    const arr: unknown = JSON.parse(raw);
    return Array.isArray(arr) ? arr.filter((x): x is string => typeof x === 'string') : [];
  } catch {
    return [];
  }
}

/** Max per-project probes in flight at once. Opening the Passport wall / the
 *  Mastermind canvas at 30+ projects previously fired an unbounded Promise.all
 *  of listSkills × N and probeRepoEvidence × N simultaneously; this caps the
 *  concurrency so the fan-out stays polite without serialising it. */
const PROBE_CONCURRENCY = 5;
/** The evidence probe is local-filesystem IPC (not remote) — wider is fine. */
const PROBE_FS_CONCURRENCY = 10;

/** Re-exported for `factoryData.tsx` and other existing importers of this
 *  module's `mapWithConcurrency` — the canonical implementation now lives in
 *  `@/lib/concurrency` (hoisted out of here and `sceneStore.ts`, which had an
 *  independent copy of the exact same limiter). Import `@/lib/concurrency`
 *  directly in new code. */
export { mapWithConcurrency };

/** Last successfully published snapshot — module scope so a REMOUNT paints
 *  instantly from cache (stale-while-revalidate) instead of a big-bang reload.
 *  Refreshed on every publish; a background rebuild still runs on mount when
 *  the cache is older than CACHE_FRESH_MS. */
let cachedSnapshot: {
  passports: AppPassport[];
  rawByProject: Map<string, ImproveRaw>;
  generatedAt: string | null;
  measured: boolean;
  at: number;
} | null = null;
const CACHE_FRESH_MS = 60_000;

/** Telemetry sweeps are app-session work, not per-mount work — visiting the
 *  wall five times in ten minutes must not mine transcripts five times. */
let lastSweepAt = 0;
const SWEEP_MIN_INTERVAL_MS = 15 * 60_000;

/** Where one passport build reports to: the mounted hook's state, or nothing
 *  but the module cache (a prefetch). */
interface BuildSink {
  /** False once a newer build has started (latest-wins). */
  isCurrent: () => boolean;
  /** The transient one-IPC-deep skeleton frame (never cached). */
  skeleton: (passports: AppPassport[], rawByProject: Map<string, ImproveRaw>) => void;
  publish: (passports: AppPassport[], rawByProject: Map<string, ImproveRaw>, generatedAt: string | null, measured: boolean) => void;
}

/** One full passport build: skeleton, phase 0, phase 1, phase 2. Module-level
 *  so a prefetch can run it before any surface mounts (see prefetchPassportData). */
async function runPassportBuild(regen: boolean, projectId: string | undefined, sink: BuildSink): Promise<void> {
    // Every publish also refreshes the module cache so the NEXT mount paints
  // from it instantly. Guarded: if a newer build has since started, this
  // build's data is stale and must not overwrite the cache or state.
  const publish = (passports: AppPassport[], rawByProject: Map<string, ImproveRaw>, generatedAt: string | null, measured: boolean) => {
    if (!sink.isCurrent()) return;
    cachedSnapshot = { passports, rawByProject, generatedAt, measured, at: Date.now() };
    sink.publish(passports, rawByProject, generatedAt, measured);
  };
  // PHASE -1 — the SKELETON paint, one IPC deep.
  //
  // `listProjects()` and the metadata read used to be awaited together, so
  // the first frame could not arrive until the SLOWER of the two did — and on
  // a workspace with no cached scan the metadata arm is a full cross-project
  // generation. The Mastermind canvas held itself behind that with a
  // `LoadingSpinner` fallback that renders `null`, which made the cold open a
  // blank rectangle for as long as the slowest project took.
  //
  // The project list alone is enough to place every island. Fire both, but
  // publish off the list the moment IT lands rather than waiting for its
  // partner. Guarded to the first-ever load of an app session: a cached
  // snapshot or an explicit rescan already has real data on screen, and
  // painting placeholders over it would be a regression dressed as progress.
  // A knowledge-registry checkout is a project so a session can be
  // dispatched into it, not so it can be graded: it has no CI, no deploy,
  // no monitoring and no support channel, so every passport dimension would
  // read as a gap it can never close. The wall is also what places the
  // Mastermind stations the idea scan runs from, so this one filter covers
  // all three.
  const projectsP = listProjects().then(codeProjectsOnly);
  const cachedP = regen ? generateCrossProjectMetadata(projectId) : getCrossProjectMetadata();
  if (!cachedSnapshot && !regen) {
    const early = await projectsP.catch(() => [] as DevProject[]);
    if (early.length > 0 && sink.isCurrent()) {
      const skeletons = sortByNameAsc(early.map(derivePassportSkeleton));
      const rawSk = new Map<string, ImproveRaw>();
      // NOT published through `publish()`: that writes `cachedSnapshot`, and
      // caching placeholders would make the NEXT mount paint unmeasured cells
      // from cache and never learn better. This frame is deliberately
      // transient — it exists on screen and nowhere else.
      sink.skeleton(skeletons, rawSk);
    }
  }
  const [projects, cached] = await Promise.all([projectsP, cachedP]);
  // First run (no cached scan yet) → generate one so the Wall is never empty
  // when projects exist but have never been cross-scanned.
  const map = cached ?? (await generateCrossProjectMetadata());
  const byId = new Map(projects.map((p) => [p.id, p]));

  // PHASE 0 — metadata-only paint (2 IPC total): covers render immediately
  // with no skills/telemetry extras (derives fall back to their heuristics;
  // those cells fill in on the phase-1 publish moments later). Only for the
  // first-ever load of an app session — a cached snapshot or a rescan means
  // real data is already on screen, and painting a degraded frame over it
  // would be a regression, not progress.
  if (!cachedSnapshot && !regen) {
    const p0: AppPassport[] = [];
    const raw0 = new Map<string, ImproveRaw>();
    for (const meta of map.projects) {
      const project = byId.get(meta.project_id);
      if (!project) continue;
      raw0.set(project.id, { project, meta });
      p0.push(derivePassportFromMetadata(meta, project));
    }
    publish(sortByNameAsc(p0), raw0, map.generated_at, false);
  }

  // Reusable skills: each project's .claude/skills + the global library. Build a
  // catalog (name → first source) so a project can adopt skills its siblings have.
  const [globalSkills, projectSkillLists, usageRows, docRotRows, memHealthRows, credentials] = await Promise.all([
    listSkillsGlobal().catch((err) => { silentCatch('usePassportData:listSkillsGlobal')(err); return []; }),
    mapWithConcurrency(map.projects, PROBE_CONCURRENCY, (m) =>
      listSkills(m.project_id).then((s) => [m.project_id, s] as const).catch((err) => { silentCatch('usePassportData:listSkills')(err); return [m.project_id, []] as const; })),
    getSkillUsageOverview().catch((err) => { silentCatch('usePassportData:getSkillUsageOverview')(err); return [] as SkillUsageRow[]; }),
    getDocRotOverview().catch((err) => { silentCatch('usePassportData:getDocRotOverview')(err); return [] as DocRotRow[]; }),
    getMemoryHealthOverview().catch((err) => { silentCatch('usePassportData:getMemoryHealthOverview')(err); return [] as MemoryHealthRow[]; }),
    // Vault credentials — resolve each project's bound support connector to
    // its channel type (Support dimension). Tolerant: no vault, no channels.
    listCredentials().catch((err) => { silentCatch('usePassportData:listCredentials')(err); return []; }),
  ]);
  const credServiceById = new Map(credentials.map((c) => [c.id, c.serviceType.toLowerCase()]));
  // Doc-rot rollup per project (P2). Four independent tallies, not a
  // pass/fail split: `unverifiable` docs are ones the scan could not judge
  // (no coupling), and they must never disappear into the clean remainder.
  // Absent rows = scan hasn't run for that project → no rollup, never a
  // guessed zero.
  const docRotByProject = new Map<string, DocRotRollup>();
  for (const r of docRotRows) {
    let agg = docRotByProject.get(r.project_id);
    if (!agg) {
      agg = { tracked: 0, dirty: 0, broken: 0, unverifiable: 0, neverRead: 0 };
      docRotByProject.set(r.project_id, agg);
    }
    agg.tracked += 1;
    if (r.dirty_since) agg.dirty += 1;
    if (r.broken_refs.length > 0) agg.broken += 1;
    // `status` already applies the precedence (broken > stale >
    // unverifiable), so this counts only docs with no other verdict.
    if (r.status === 'unverifiable') agg.unverifiable += 1;
    if (r.last_read_at === null) agg.neverRead += 1;
  }
  // Memory-health rollup per project (P3) — the latest snapshot + live
  // disputed count. Absent = the project has no bound team or the sweep
  // hasn't run; the memory row then omits its health sub-label.
  const memHealthByProject = new Map(memHealthRows.map((r) => [r.project_id, r]));
  // Usage telemetry (P1) — registry rows keyed for the two lookups the wall
  // needs: this project's copy first, the global library copy as fallback.
  const usageByProject = new Map<string, Map<string, SkillUsageRow>>();
  const usageGlobal = new Map<string, SkillUsageRow>();
  for (const r of usageRows) {
    if (r.scope === 'project' && r.project_id) {
      let m = usageByProject.get(r.project_id);
      if (!m) { m = new Map(); usageByProject.set(r.project_id, m); }
      m.set(r.name, r);
    } else if (r.scope === 'global') {
      usageGlobal.set(r.name, r);
    }
  }
  // hash → global name, for the "your library already has this content under
  // another name" share-dedup (Brainiac's proposal guardrail, localized).
  const globalByHash = new Map<string, string>();
  for (const r of usageRows) {
    if (r.scope === 'global' && r.content_hash && !r.missing_since) globalByHash.set(r.content_hash, r.name);
  }
  const skillCatalog = new Map<string, { source: string | null; description: string | null; category: string | null }>();
  for (const g of globalSkills) if (!skillCatalog.has(g.name)) skillCatalog.set(g.name, { source: null, description: g.description, category: g.category });
  for (const [pid, list] of projectSkillLists) for (const s of list) if (!skillCatalog.has(s.name)) skillCatalog.set(s.name, { source: pid, description: s.description, category: s.category });
  const installedByProject = new Map(projectSkillLists.map(([pid, list]) => [pid, new Set(list.map((s) => s.name))]));
  // Shared-vs-specific split: a skill counts as SHARED (reused) when its name
  // also exists in the global library or in a sibling project; the rest are
  // specific to that codebase — the split the skills cell + modal render.
  const globalNames = new Set(globalSkills.map((g) => g.name));
  const nameOwners = new Map<string, number>();
  for (const [, list] of projectSkillLists) for (const s of list) nameOwners.set(s.name, (nameOwners.get(s.name) ?? 0) + 1);
  const isShared = (name: string) => globalNames.has(name) || (nameOwners.get(name) ?? 0) > 1;

  // Assemble passports + raw rows from everything above, for a given
  // evidence map — called twice (see TWO-PHASE PUBLISH below).
  const assemble = (evidenceById: Map<string, RepoEvidence | null>, probeFailed: ReadonlySet<string> = new Set()) => {
  const rawByProject = new Map<string, ImproveRaw>();
  const passports: AppPassport[] = [];
  for (const meta of map.projects) {
    const project = byId.get(meta.project_id);
    if (!project) continue;
    const installed = installedByProject.get(meta.project_id) ?? new Set<string>();
    const installedList = projectSkillLists.find(([pid]) => pid === meta.project_id)?.[1] ?? [];
    const hasSkills = installed.size > 0;
    const reused = [...installed].filter(isShared).length;
    // Usage per installed skill: the project copy's registry row, else the
    // global copy's. Dormancy is Brainiac's age-guarded rule, computed in Rust.
    const projUsage = usageByProject.get(meta.project_id);
    const usageFor = (name: string) => projUsage?.get(name) ?? usageGlobal.get(name);
    const skillUsage: Record<string, { invokes30d: number; lastInvokedAt: string | null; dormant: boolean }> = {};
    let dormant = 0;
    for (const name of installed) {
      const u = usageFor(name);
      if (!u) continue;
      skillUsage[name] = { invokes30d: u.invokes_30d, lastInvokedAt: u.last_invoked_at, dormant: u.dormant };
      if (u.dormant) dormant += 1;
    }
    const skillCounts = { reused, own: installed.size - reused, dormant };
    const evidence = evidenceById.get(meta.project_id) ?? null;
    const skillsToAdd = [...skillCatalog.entries()]
      .filter(([name, info]) => !installed.has(name) && info.source !== meta.project_id)
      .map(([name, info]) => ({ name, source: info.source, description: info.description, category: info.category }));
    // Liveliness of adopt candidates at their SOURCE — a skill used 12× in 30d
    // elsewhere is a better adoption bet than one nobody invokes.
    const catalogUsage: Record<string, { invokes30d: number; lastInvokedAt: string | null }> = {};
    for (const c of skillsToAdd) {
      const u = usageGlobal.get(c.name) ?? (c.source ? usageByProject.get(c.source)?.get(c.name) : undefined);
      if (u) catalogUsage[c.name] = { invokes30d: u.invokes_30d, lastInvokedAt: u.last_invoked_at };
    }
    // Share candidates: this project's skills the global library doesn't have —
    // by name AND by content (an identical library skill under another name
    // means the library already decided; don't re-generalize it).
    const skillsToShare = installedList
      .filter((s) => !globalNames.has(s.name))
      .filter((s) => {
        const hash = projUsage?.get(s.name)?.content_hash;
        return !(hash && globalByHash.has(hash));
      })
      .map((s) => ({ name: s.name, description: s.description, category: s.category }));
    const docRot = docRotByProject.get(meta.project_id);
    const mh = memHealthByProject.get(meta.project_id);
    const memHealth = mh ? { score: mh.score, prevScore: mh.prev_score, disputed: mh.disputed, capturedAt: mh.captured_at } : undefined;
    // Support dimension: the bound support credential's serviceType → the
    // incoming channel type it represents.
    const supportService = project.support_credential_id ? credServiceById.get(project.support_credential_id) : undefined;
    const supportChannels = supportService ? [SUPPORT_CHANNEL[supportService] ?? supportService] : [];
    // Data-analysis dimension: user-declared related project ids → names.
    // Unknown ids (deleted projects) drop out rather than rendering stale.
    const dataLinks = parseDataLinkIds(project.data_links)
      .map((id) => byId.get(id)?.name)
      .filter((n): n is string => Boolean(n));
    rawByProject.set(project.id, { project, meta, hasSkills, skillCounts, skillUsage, catalogUsage, skillsToAdd, skillsToShare, evidence, docRot, memHealth });
    passports.push(derivePassportFromMetadata(meta, project, { hasSkills, evidence, skillCounts, docRot, memHealth, dataLinks, supportChannels, probeFailed: probeFailed.has(meta.project_id) }));
  }
  return { passports: sortByNameAsc(passports), rawByProject };
  };

  // TWO-PHASE PUBLISH (optimizer pass): the evidence probe is the slowest
  // fan-out (N local-FS IPC calls) and used to gate the ENTIRE first paint.
  // Phase 1 publishes evidence-less passports the moment the metadata +
  // skills resolve (derives fall back to their heuristics); phase 2 merges
  // real evidence in as one second commit. History snapshots only record the
  // final, evidence-complete build.
  const phase1 = assemble(new Map());
  publish(phase1.passports, phase1.rawByProject, map.generated_at, false);

  // Deep evidence (D1): a deterministic file probe per project, in parallel.
  // A project with no root path is "not probed" (evidence null, heuristics).
  // A probe that REJECTS is a failed read, carried separately so the derive
  // marks it `repoUnreadable` instead of grading it like an empty repo.
  const evidenceById = new Map<string, RepoEvidence | null>();
  const probeFailed = new Set<string>();
  await mapWithConcurrency(map.projects, PROBE_FS_CONCURRENCY, async (m) => {
    const proj = byId.get(m.project_id);
    let ev: RepoEvidence | null = null;
    if (proj?.root_path) {
      try {
        ev = await probeRepoEvidence(proj.root_path);
      } catch (err) {
        silentCatch('usePassportData:probeRepoEvidence')(err);
        probeFailed.add(m.project_id);
      }
    }
    evidenceById.set(m.project_id, ev);
  });
  const phase2 = assemble(evidenceById, probeFailed);
  // Append to the local readiness history (deduped) so the cover sparkline +
  // "since last scan" delta accrue across scans. Best-effort, never blocks.
  // Gated like publish(): a superseded build's readings are stale, and
  // recording them after the newer build's would append a false regression
  // to the series that the cover's "since last scan" delta then reports.
  // An unreadable repo is not a reading at all: recording it would put a
  // one-scan dip to zero in the series that recovers on the next scan.
  if (sink.isCurrent()) recordSnapshot(phase2.passports.filter((p) => !p.repoUnreadable), Date.now());
  publish(phase2.passports, phase2.rawByProject, map.generated_at, true);
}

/** A prefetch build in flight (hover / idle intent before navigation). A hook
 *  that mounts meanwhile adopts its result instead of starting a second build. */
let prefetchInflight: Promise<void> | null = null;

const NO_SINK: BuildSink = { isCurrent: () => true, skeleton: () => {}, publish: () => {} };

/**
 * Warm the passport cache ahead of navigation, the way a browser's preload
 * scanner fetches what the next page will need. No-op when a measured cache is
 * fresh or a prefetch is already running. Resolves when the measured (phase 2)
 * passports are cached; never rejects.
 */
export function prefetchPassportData(): Promise<void> {
  if (cachedSnapshot?.measured && Date.now() - cachedSnapshot.at < CACHE_FRESH_MS) return Promise.resolve();
  if (prefetchInflight) return prefetchInflight;
  prefetchInflight = runPassportBuild(false, undefined, NO_SINK)
    .catch(silentCatch('usePassportData:prefetch'))
    .finally(() => { prefetchInflight = null; });
  return prefetchInflight;
}

/** Slugs of the cached passports (a prefetch's input to the per-project loads). */
export function cachedPassportSlugs(): string[] {
  return cachedSnapshot ? cachedSnapshot.passports.map((p) => p.identity.slug) : [];
}

export function usePassportData(): PassportData {
  const [state, setState] = useState<{ passports: AppPassport[]; rawByProject: Map<string, ImproveRaw>; loading: boolean; error: string | null; generatedAt: string | null; measured: boolean }>(
    () => cachedSnapshot
      ? { passports: cachedSnapshot.passports, rawByProject: cachedSnapshot.rawByProject, loading: false, error: null, generatedAt: cachedSnapshot.generatedAt, measured: cachedSnapshot.measured }
      : { passports: [], rawByProject: EMPTY, loading: true, error: null, generatedAt: null, measured: false },
  );
  const [rescanning, setRescanning] = useState(false);
  const [rescanningProject, setRescanningProject] = useState<string | null>(null);
  // Five independent callers can invoke `build()` (mount, telemetry sweep,
  // rescan, rescanProject, the factory-process-complete listener). Without a
  // generation token, whichever build's publish() lands LAST wins — even if
  // it started before an explicit user-requested rescan. See
  // createLatestWins() for the mechanism.
  const buildLatestWins = useRef(createLatestWins()).current;

  const build = useCallback((regen: boolean, projectId?: string) => {
    const token = buildLatestWins.next();
    return runPassportBuild(regen, projectId, {
      isCurrent: () => buildLatestWins.isCurrent(token),
      skeleton: (passports, rawByProject) => setState({ passports, rawByProject, loading: true, error: null, generatedAt: null, measured: false }),
      publish: (passports, rawByProject, generatedAt, measured) => setState({ passports, rawByProject, loading: false, error: null, generatedAt, measured }),
    });
  }, [buildLatestWins]);

  useEffect(() => {
    // Stale-while-revalidate: the cached snapshot already painted via the
    // useState initializer. A fresh cache (< CACHE_FRESH_MS) skips the rebuild
    // entirely (rapid tab toggles cost zero IPC); a stale one refreshes in the
    // background behind the instantly-painted data.
    let cancelled = false;
    // A prefetch (nav hover / section idle) is already building: adopt its
    // result rather than racing it with a second N-project fan-out.
    const pending = prefetchInflight;
    if (pending) {
      void pending.then(() => {
        const snap = cachedSnapshot;
        if (!cancelled && snap) setState({ passports: snap.passports, rawByProject: snap.rawByProject, loading: false, error: null, generatedAt: snap.generatedAt, measured: snap.measured });
      });
      return () => { cancelled = true; };
    }
    if (cachedSnapshot?.measured && Date.now() - cachedSnapshot.at < CACHE_FRESH_MS) return;
    build(false).catch((e) => {
      silentCatch('usePassportData:initialBuild')(e);
      if (!cancelled) setState((s) => ({ ...s, loading: false, error: extractMessage(e) }));
    });
    return () => { cancelled = true; };
  }, [build]);

  // Telemetry sweeps (P1 skills + P2 doc rot) — once per mount, then re-derive
  // so fresh counts reach the cells. ORDER MATTERS: the rot scan runs before
  // transcript mining so backfilled doc reads stamp `was_dirty` against real
  // dirty state. Both bounded (rot scan 6h-throttled per project; mining
  // `exhausted` → continue, max 3 rounds) and warn-only: telemetry must never
  // break the wall.
  useEffect(() => {
    if (Date.now() - lastSweepAt < SWEEP_MIN_INTERVAL_MS) return;
    lastSweepAt = Date.now();
    let cancelled = false;
    const run = () => {
      if (cancelled) return;
      void (async () => {
        try {
          await scanDocRot().catch(silentCatch('usePassportData:docRotScan'));
          await scanMemoryHealth().catch(silentCatch('usePassportData:memHealthScan'));
          for (let i = 0; i < 3; i++) {
            const s = await scanSkillUsage();
            if (cancelled || !s.exhausted) break;
          }
          if (!cancelled) build(false).catch(silentCatch('usePassportData:usageRebuild'));
        } catch (e) {
          silentCatch('usePassportData:skillUsageScan')(e);
        }
      })();
    };
    // DEFERRED OFF FIRST PAINT: this sweep is background telemetry that ends in
    // a second full `build()` — running it in the mount tick put transcript
    // mining and another N-project fan-out in direct competition with the
    // fetches the canvas is actually waiting on. Idle (or a 4s floor) means the
    // surface is interactive first; the 15-min throttle above is unchanged.
    const idle = typeof requestIdleCallback === 'function'
      ? requestIdleCallback(run, { timeout: 10_000 })
      : window.setTimeout(run, 4_000);
    return () => {
      cancelled = true;
      if (typeof requestIdleCallback === 'function') cancelIdleCallback(idle as number);
      else window.clearTimeout(idle as number);
    };
  }, [build]);

  const rescan = useCallback(() => {
    setRescanning(true);
    build(true)
      .catch((e) => { silentCatch('usePassportData:rescan')(e); setState((s) => ({ ...s, error: extractMessage(e) })); })
      .finally(() => setRescanning(false));
  }, [build]);

  // Project-scoped rescan — only the target re-aggregates in Rust; siblings
  // carry over from the cached map. Same re-derive downstream.
  const rescanProject = useCallback((projectId: string) => {
    setRescanningProject(projectId);
    return build(true, projectId)
      .catch((e) => { silentCatch('usePassportData:rescanProject')(e); setState((s) => ({ ...s, error: extractMessage(e) })); })
      .finally(() => setRescanningProject(null));
  }, [build]);

  const reload = useCallback(() => {
    build(false).catch((e) => { silentCatch('usePassportData:reload')(e); setState((s) => ({ ...s, error: extractMessage(e) })); });
  }, [build]);

  // Refresh the Wall when a Factory-initiated deploy/scan finishes while the user
  // is still viewing it. eventBridge dispatches `factory-process-complete` after
  // resolving the activity-dock entry (globally, so it fires regardless of which
  // module is open); navigating away + back already remounts + reloads, so this
  // covers the stay-on-page case. A SCAN regenerates the cross-project metadata
  // (build(true)) — the context-graph level is derived from that aggregate, so a
  // plain re-derive off the cache would leave the score unchanged after a scan; a
  // DEPLOY only changed the repo, so a cheap re-derive from fresh project rows is
  // enough. Debounced so a burst of completions coalesces into one rebuild.
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | null = null;
    const onComplete = (e: Event) => {
      const kind = (e as CustomEvent<{ kind?: string }>).detail?.kind;
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => {
        build(kind === 'scan').catch((err) => {
          silentCatch('usePassportData:onFactoryProcessComplete')(err);
          setState((s) => ({ ...s, error: extractMessage(err) }));
        });
      }, 1200);
    };
    window.addEventListener('personas:factory-process-complete', onComplete);
    return () => {
      window.removeEventListener('personas:factory-process-complete', onComplete);
      if (timer) clearTimeout(timer);
    };
  }, [build]);

  return { ...state, rescanning, rescanningProject, rescan, rescanProject, reload };
}
