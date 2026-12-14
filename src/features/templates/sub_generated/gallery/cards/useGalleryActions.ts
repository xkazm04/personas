import { useState, useMemo, useCallback, useEffect, useRef } from 'react';
import { toastCatch } from '@/lib/silentCatch';
import { getConnectorMeta } from '@/lib/connectors/connectorMeta';
import { useVaultStore } from "@/stores/vaultStore";
import { deleteDesignReview, cleanupDuplicateReviews, backfillServiceFlow, backfillRelatedTools } from '@/api/overview/reviews';
import { computeAdoptionReadiness } from '../../shared/adoptionReadiness';
import { useConnectorReadiness } from '../../shared/useConnectorReadiness';
import { computeDifficulty, computeSetupLevel } from '../../shared/templateComplexity';
import { deriveArchCategories } from '../../shared/architecturalCategories';
import { getCachedDesignResult, getCachedLightFields } from './reviewParseCache';
import type { CredentialModalTarget } from '../modals/TemplateModals';
import type { PersonaDesignReview } from '@/lib/bindings/PersonaDesignReview';
import type { CredentialMetadata, ConnectorDefinition } from '@/lib/types/types';

/**
 * Encapsulates admin actions (delete, cleanup, backfill),
 * readiness scoring, and credential modal state for the gallery.
 */
export function useGalleryActions(
  allItems: PersonaDesignReview[],
  total: number,
  sortBy: string,
  credentials: CredentialMetadata[],
  connectorDefinitions: ConnectorDefinition[],
  refresh: () => void,
  unfilteredTotal?: number,
  coverageFilter = 'all',
  componentFilter: string[] = [],
  difficultyFilter: string[] = [],
  setupFilter: string[] = [],
) {
  // -- Readiness scoring --------------------------------------------
  const installedConnectorNames = useMemo(
    () => new Set(connectorDefinitions.map((c) => c.name)),
    [connectorDefinitions],
  );
  const credentialServiceTypes = useMemo(
    () => new Set(credentials.map((c) => c.service_type)),
    [credentials],
  );

  // -- Authoritative connector readiness ------------------------------
  // ONE batch IPC per gallery data change (NOT per card): the union of every
  // connector the loaded page names, resolved by the same Rust resolver that
  // gates execution. Recomputed only when that vocabulary actually changes, so
  // paging in more templates that reuse known connectors costs nothing.
  const galleryConnectorNames = useMemo(() => {
    const names = new Set<string>();
    for (const item of allItems) {
      for (const name of getCachedLightFields(item).connectors) names.add(name);
      const dr = getCachedDesignResult(item);
      for (const sc of dr?.suggested_connectors ?? []) {
        if (sc?.name) names.add(sc.name);
      }
    }
    return [...names];
  }, [allItems]);

  const { readiness: connectorReadiness } = useConnectorReadiness(galleryConnectorNames);

  const isReadinessSort = sortBy === 'readiness';

  const readinessScores = useMemo(() => {
    const map = new Map<string, number>();
    for (const item of allItems) {
      map.set(item.id, computeAdoptionReadiness(item, installedConnectorNames, credentialServiceTypes));
    }
    return map;
  }, [allItems, installedConnectorNames, credentialServiceTypes]);

  // Draft (unpublished) templates — seeded only in dev builds, tagged via a
  // `_draft` marker on the design_result. Isolated under the "Drafts" filter and
  // excluded from All/Ready/Partial so half-baked templates don't pollute the
  // normal views.
  const draftIds = useMemo(() => {
    const s = new Set<string>();
    for (const item of allItems) {
      const dr = getCachedDesignResult(item) as Record<string, unknown> | null;
      if (dr?._draft === true) s.add(item.id);
    }
    return s;
  }, [allItems]);

  const coverageCounts = useMemo(() => {
    let all = 0;
    let ready = 0;
    let partial = 0;
    let drafts = 0;
    for (const item of allItems) {
      if (draftIds.has(item.id)) { drafts++; continue; }
      all++;
      const score = readinessScores.get(item.id) ?? 0;
      if (score === 100) ready++;
      else if (score > 0) partial++;
    }
    void total;
    void unfilteredTotal;
    return { all, ready, partial, drafts };
  }, [allItems, readinessScores, draftIds, total, unfilteredTotal]);

  // -- Available architectural components ----------------------------
  const availableComponents = useMemo(() => {
    const counts = new Map<string, number>();
    for (const item of allItems) {
      const { connectors } = getCachedLightFields(item);
      const cats = deriveArchCategories(connectors);
      for (const cat of cats) {
        counts.set(cat.key, (counts.get(cat.key) ?? 0) + 1);
      }
    }
    return [...counts.entries()]
      .map(([key, count]) => ({ key, count }))
      .sort((a, b) => b.count - a.count);
  }, [allItems]);

  // -- Component filter helper: does item have ANY of the selected components?
  const componentFilterSet = useMemo(
    () => new Set(componentFilter),
    [componentFilter],
  );

  const difficultyFilterSet = useMemo(() => new Set(difficultyFilter), [difficultyFilter]);
  const setupFilterSet = useMemo(() => new Set(setupFilter), [setupFilter]);

  const displayItems = useMemo(() => {
    let filtered = allItems;

    // Coverage filter. Drafts are isolated under their own filter and excluded
    // from every other view (All/Ready/Partial).
    if (coverageFilter === 'drafts') {
      filtered = filtered.filter((item) => draftIds.has(item.id));
    } else {
      filtered = filtered.filter((item) => !draftIds.has(item.id));
      if (coverageFilter === 'full') {
        filtered = filtered.filter((item) => (readinessScores.get(item.id) ?? 0) === 100);
      } else if (coverageFilter === 'partial') {
        filtered = filtered.filter((item) => {
          const score = readinessScores.get(item.id) ?? 0;
          return score > 0 && score < 100;
        });
      }
    }

    // Component filter
    if (componentFilterSet.size > 0) {
      filtered = filtered.filter((item) => {
        const { connectors } = getCachedLightFields(item);
        const cats = deriveArchCategories(connectors);
        return cats.some((cat) => componentFilterSet.has(cat.key));
      });
    }

    // Difficulty filter
    if (difficultyFilterSet.size > 0) {
      filtered = filtered.filter((item) => difficultyFilterSet.has(computeDifficulty(item)));
    }

    // Setup filter
    if (setupFilterSet.size > 0) {
      filtered = filtered.filter((item) => setupFilterSet.has(computeSetupLevel(item)));
    }

    if (!isReadinessSort) return filtered;
    return [...filtered].sort((a, b) => {
      const sa = readinessScores.get(a.id) ?? 0;
      const sb = readinessScores.get(b.id) ?? 0;
      if (sb !== sa) return sb - sa;
      return b.adoption_count - a.adoption_count;
    });
  }, [isReadinessSort, allItems, readinessScores, draftIds, coverageFilter, componentFilterSet, difficultyFilterSet, setupFilterSet]);

  // -- Credential modal ---------------------------------------------
  const [credentialModalTarget, setCredentialModalTarget] = useState<CredentialModalTarget | null>(null);

  const handleCredentialSave = useCallback(
    async (values: Record<string, string>) => {
      if (!credentialModalTarget) return;
      const meta = getConnectorMeta(credentialModalTarget.connectorName);
      await useVaultStore.getState().createCredential({
        name: `${meta.label} credential`,
        service_type: credentialModalTarget.connectorName,
        data: values,
      });
      setCredentialModalTarget(null);
    },
    [credentialModalTarget],
  );

  const handleAddCredential = useCallback(
    (connectorName: string, review: PersonaDesignReview) => {
      const designResult = getCachedDesignResult(review);
      const sugConn = designResult?.suggested_connectors?.find((sc) => sc.name === connectorName) ?? null;
      const connDef = connectorDefinitions.find((d) => d.name === connectorName) ?? null;
      setCredentialModalTarget({ connectorName, suggestedConnector: sugConn, connectorDefinition: connDef });
    },
    [connectorDefinitions],
  );

  // -- Admin actions ------------------------------------------------
  const [isCleaningUp, setIsCleaningUp] = useState(false);
  const [isBackfillingPipeline, setIsBackfillingPipeline] = useState(false);
  const [isBackfillingTools, setIsBackfillingTools] = useState(false);

  // Stable: it is a prop of every memoized gallery row. Resolves to whether
  // the row is gone, so a caller can follow through (compare tray) only then.
  const handleDeleteReview = useCallback(async (id: string): Promise<boolean> => {
    try { await deleteDesignReview(id); refresh(); return true; }
    catch (err) { toastCatch('gallery:delete_template')(err); return false; }
  }, [refresh]);

  // A delete is a hard delete with no undo, so every entry point only asks;
  // the IPC runs from confirmDelete once the user has said yes.
  const [pendingDelete, setPendingDelete] = useState<{ id: string; name: string | null } | null>(null);
  const allItemsRef = useRef(allItems);
  useEffect(() => { allItemsRef.current = allItems; }, [allItems]);
  const requestDelete = useCallback((id: string, name?: string | null) => {
    const known = name ?? allItemsRef.current.find((r) => r.id === id)?.test_case_name ?? null;
    setPendingDelete({ id, name: known });
  }, []);
  const cancelDelete = useCallback(() => setPendingDelete(null), []);
  const confirmDelete = useCallback(async (onDeleted?: (id: string) => void) => {
    if (!pendingDelete) return;
    const { id } = pendingDelete;
    const deleted = await handleDeleteReview(id);
    // Close either way: a failure toasts, and toasts render under portal modals.
    setPendingDelete(null);
    if (deleted) onDeleted?.(id);
  }, [pendingDelete, handleDeleteReview]);

  const handleCleanupDuplicates = async () => {
    setIsCleaningUp(true);
    try { await cleanupDuplicateReviews(); refresh(); }
    catch (err) { toastCatch('gallery:cleanup_duplicates')(err); }
    finally { setIsCleaningUp(false); }
  };

  const handleBackfillPipeline = async () => {
    setIsBackfillingPipeline(true);
    try { await backfillServiceFlow(); refresh(); }
    catch (err) { toastCatch('gallery:backfill_service_flow')(err); }
    finally { setIsBackfillingPipeline(false); }
  };

  const handleBackfillTools = async () => {
    setIsBackfillingTools(true);
    try { await backfillRelatedTools(); refresh(); }
    catch (err) { toastCatch('gallery:backfill_related_tools')(err); }
    finally { setIsBackfillingTools(false); }
  };

  return {
    installedConnectorNames,
    credentialServiceTypes,
    connectorReadiness,
    readinessScores,
    coverageCounts,
    displayItems,
    availableComponents,
    credentialModalTarget,
    clearCredentialModal: () => setCredentialModalTarget(null),
    handleCredentialSave,
    handleAddCredential,
    handleDeleteReview,
    pendingDelete,
    requestDelete,
    cancelDelete,
    confirmDelete,
    isCleaningUp,
    handleCleanupDuplicates,
    isBackfillingPipeline,
    handleBackfillPipeline,
    isBackfillingTools,
    handleBackfillTools,
  };
}
