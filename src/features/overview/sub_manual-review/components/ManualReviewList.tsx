import { useEffect, useState, useMemo, useCallback } from 'react';
import Button from '@/features/shared/components/buttons/Button';
import { motion, AnimatePresence } from 'framer-motion';
import { ClipboardCheck, Plus, BookOpen, Trash2, CheckCircle2, FilterX } from 'lucide-react';
import { useTranslation } from '@/i18n/useTranslation';
import { IllustrationEmptyState } from '@/features/overview/shared/emptyStatePrototype';
import { useOverviewStore } from "@/stores/overviewStore";
import { useShallow } from 'zustand/react/shallow';
import { useSystemStore } from "@/stores/systemStore";
import { useAgentStore } from "@/stores/agentStore";
import { useToastStore } from "@/stores/toastStore";
import { usePersonaMap, useEnrichedRecords } from "@/hooks/utility/data/usePersonaMap";
import { ContentBox, ContentHeader, ContentBody } from '@/features/shared/components/layout/ContentLayout';
import { FilterBar } from '@/features/shared/components/overlays/FilterBar';
import type { ManualReviewStatus } from '@/lib/bindings/ManualReviewStatus';
import type { PersonaManualReview } from '@/lib/bindings/PersonaManualReview';
import type { ManualReviewItem } from '@/lib/types/types';
import { seedMockManualReview, gcStaleManualReviews, deleteAllManualReviews, getManualReviewCounts } from '@/api/overview/reviews';
import { isDecisionConflict, resolveReviewRow } from '@/lib/decisions/rowWrites';
import { ConfirmDialog } from '@/features/shared/components/feedback/ConfirmDialog';
import { silentCatch, toastCatch } from '@/lib/silentCatch';
import { reviewStatusLabel, resolveReviewQueueView, shouldAutoOpenFirstReview, type FilterStatus, type SourceFilter } from '../libs/reviewHelpers';
import { InlineErrorBanner } from '@/features/shared/components/feedback/InlineErrorBanner';
import { useManualReviewQueue } from '../hooks/useManualReviewQueue';
import { useFilteredCollection } from '@/hooks/utility/data/useFilteredCollection';
import { usePolling, POLLING_CONFIG } from '@/hooks/utility/timing/usePolling';
import { BulkActionBar } from './BulkActionBar';
import { dashboardItem } from '@/lib/utils/animation/animationPresets';
import { useMotion } from '@/hooks/utility/interaction/useMotion';
import { createLogger } from "@/lib/log";
import { IS_MOBILE } from '@/lib/utils/platform/platform';

const logger = createLogger("manual-review");
import { ReviewInboxPanel } from './ReviewInboxPanel';
import { DecisionModeTabs, type DecisionMode } from './DecisionModeTabs';
import { BacklogPanel } from './backlog/BacklogPanel';
import { useBacklogQueue } from './backlog/useBacklogQueue';
import { ReviewFilterTrailing } from './ReviewFilterTrailing';
import { PendingDecisionList } from './PendingDecisionList';
import { useReloadOnDeckClose } from '../libs/decisionDeckDoors';
import { resolveInPool, summarizeBulkOutcome } from '../libs/bulkResolve';

/**
 * Shape a raw `PersonaManualReview` row (as returned by the layered
 * `useManualReviewQueue`) into the `ManualReviewItem` the review UI
 * consumes — mirrors the transform the old fetch-all `overviewSlice`
 * path used to do.
 */
function shapeReview(r: PersonaManualReview): ManualReviewItem {
  return {
    id: r.id,
    persona_id: r.persona_id,
    execution_id: r.execution_id,
    review_type: r.severity,
    content: r.title + (r.description ? `\n${r.description}` : ''),
    severity: r.severity,
    status: r.status,
    reviewer_notes: r.reviewer_notes,
    context_data: r.context_data,
    suggested_actions: r.suggested_actions,
    title: r.title,
    // Carried in its own field as well as inside `content`: the pending focus
    // flow renders `description`, and until this line it was always undefined
    // there -- the cast to `TriageReview` (whose `description` is optional) let
    // the gap type-check, so every pending review lost its reasoning.
    description: r.description,
    created_at: r.created_at,
    resolved_at: r.resolved_at,
  };
}

export default function ManualReviewList() {
  const { t, tx } = useTranslation();
  // Approvals is a decision CENTER: two kinds of "should this be accepted?"
  // — persona reviews and the Dev Tools backlog — behind one shell instead of
  // two surfaces in two idioms.
  const [mode, setMode] = useState<DecisionMode>('reviews');
  // Deep-link handoff (mirror of `pendingTaskFocusId`): another surface can ask
  // Approvals to open on a specific decision mode. Consumed once on mount and
  // cleared, so a later manual tab change isn't reverted on the next remount.
  useEffect(() => {
    const pending = useSystemStore.getState().pendingApprovalsMode;
    if (!pending) return;
    setMode(pending);
    useSystemStore.getState().setPendingApprovalsMode(null);
  }, []);
  // Hoisted out of BacklogPanel deliberately: the mode tab has to show the
  // backlog's pending count BEFORE the user opens that tab, so the queue is
  // owned here and handed down.
  const backlog = useBacklogQueue();
  const [confirmingDeleteAll, setConfirmingDeleteAll] = useState(false);
  const [isDeletingAll, setIsDeletingAll] = useState(false);
  const {
    cloudReviews, fetchCloudReviews,
  } = useOverviewStore(useShallow((s) => ({
    cloudReviews: s.cloudReviews,
    fetchCloudReviews: s.fetchCloudReviews,
  })));
  const isCloudConnected = useSystemStore((s) => s.cloudConfig?.is_connected ?? false);
  const personas = useAgentStore((s) => s.personas);
  const personaMap = usePersonaMap();

  const [filter, setFilter] = useState<FilterStatus>('pending');
  const [sourceFilter, setSourceFilter] = useState<SourceFilter>('all');
  const [selectedPersonaId, setSelectedPersonaId] = useState('');
  const [activeReviewId, setActiveReviewId] = useState<string | null>(null);
  const [isProcessing, setIsProcessing] = useState(false);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [confirmAction, setConfirmAction] = useState<ManualReviewStatus | null>(null);
  const [isBulkProcessing, setIsBulkProcessing] = useState(false);

  // Layered fetch — L0 counts + L1/L2 keyset pages. Status + persona
  // filters are pushed server-side; the client never materialises the
  // whole persona_manual_reviews table (see useManualReviewQueue).
  const reviewQueue = useManualReviewQueue({
    status: filter === 'all' ? undefined : filter,
    personaId: selectedPersonaId || undefined,
  });
  // `reload` is a stable useCallback from useLayeredList; destructure it so the
  // memoized handlers below can depend on the function itself rather than the
  // per-render `reviewQueue` object (which would defeat their memoization).
  const reloadQueue = reviewQueue.reload;

  // `delete_all_manual_reviews` takes no persona argument: it deletes every
  // agent's reviews. The queue's L0 counts are persona-scoped, so with an agent
  // picked they understated the delete. Without a persona filter the scoped
  // total IS the unscoped one; with one, read the unscoped count separately.
  const scopedTotal = reviewQueue.counts?.total;
  const [unscopedTotalRead, setUnscopedTotalRead] = useState<number | null>(null);
  useEffect(() => {
    if (!selectedPersonaId) return;
    getManualReviewCounts()
      .then((c) => setUnscopedTotalRead(c.total))
      .catch(silentCatch('ManualReviewList:unscopedTotal'));
  }, [selectedPersonaId, scopedTotal]);
  const unscopedTotal = selectedPersonaId ? (unscopedTotalRead ?? 0) : (scopedTotal ?? 0);
  const [deleteAllCount, setDeleteAllCount] = useState(0);

  const localReviews = useMemo(
    () => reviewQueue.rows.map(shapeReview),
    [reviewQueue.rows],
  );
  const enrichedManualReviews = useEnrichedRecords(localReviews, personaMap);
  const enrichedCloudReviews = useEnrichedRecords(cloudReviews, personaMap);

  usePolling(fetchCloudReviews, {
    interval: POLLING_CONFIG.cloudReviews.interval,
    enabled: isCloudConnected,
    maxBackoff: POLLING_CONFIG.cloudReviews.maxBackoff,
  });

  const allReviews = useMemo(() => {
    const local = enrichedManualReviews.map((r) => ({ ...r, source: 'local' as const }));
    const merged = [...local, ...enrichedCloudReviews];
    merged.sort((a, b) => new Date(b.created_at).getTime() - new Date(a.created_at).getTime());
    return merged;
  }, [enrichedManualReviews, enrichedCloudReviews]);

  // Filter-tab badges read the L0 counts (one GROUP BY) for the local
  // reviews — accurate over the whole table even though only a page is
  // loaded — plus the (small, fully-loaded) cloud set.
  const statusCounts = useMemo(() => {
    const cloud = { pending: 0, approved: 0, rejected: 0, resolved: 0 };
    for (const r of enrichedCloudReviews) {
      if (r.status in cloud) cloud[r.status as keyof typeof cloud]++;
    }
    const c = reviewQueue.counts;
    return {
      all: (c?.total ?? 0) + enrichedCloudReviews.length,
      pending: (c?.pending ?? 0) + cloud.pending,
      approved: (c?.approved ?? 0) + cloud.approved,
      rejected: (c?.rejected ?? 0) + cloud.rejected,
      resolved: (c?.resolved ?? 0) + cloud.resolved,
    };
  }, [reviewQueue.counts, enrichedCloudReviews]);

  const reviewMap = useMemo(() => new Map(allReviews.map((r) => [r.id, r])), [allReviews]);

  const { filtered: filteredReviews } = useFilteredCollection(allReviews, {
    exact: [
      { field: 'status', value: filter === 'all' ? null : filter },
      { field: 'source' as keyof typeof allReviews[0], value: sourceFilter === 'all' ? null : sourceFilter, fallback: 'local' },
      { field: 'persona_id', value: selectedPersonaId || null },
    ],
  });

  // Ghost / error / empty / list — the one place that decides which body the
  // queue paints, so a failed fetch can never be spelled as inbox-zero.
  // Empty splits by cause: never-had-any (first-run hero) vs caught-up vs
  // no-match, decided from the unscoped total rather than the filtered rows.
  const narrowed = selectedPersonaId !== '' || sourceFilter !== 'all';
  const queueView = resolveReviewQueueView({
    loading: reviewQueue.loading,
    error: reviewQueue.error,
    visibleCount: filteredReviews.length,
    total: unscopedTotal + enrichedCloudReviews.length,
    status: filter,
    narrowed,
  });
  const clearFilters = useCallback(() => {
    setFilter('all');
    setSelectedPersonaId('');
    setSourceFilter('all');
  }, []);

  const activeReview = useMemo(() => filteredReviews.find((r) => r.id === activeReviewId) ?? null, [filteredReviews, activeReviewId]);
  useEffect(() => {
    if (shouldAutoOpenFirstReview({ hasActive: activeReview != null, visibleCount: filteredReviews.length, isMobile: IS_MOBILE })) {
      setActiveReviewId(filteredReviews[0]!.id);
    }
  }, [activeReview, filteredReviews]);
  useEffect(() => { setSelectedIds(new Set()); setConfirmAction(null); }, [filter, sourceFilter, selectedPersonaId]);
  const selectablePendingIds = useMemo(() => new Set(filteredReviews.filter((r) => r.status === 'pending').map((r) => r.id)), [filteredReviews]);

  const toggleSelect = useCallback((id: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id); else next.add(id);
      return next;
    });
  }, []);

  const toggleSelectAll = useCallback(() => {
    setSelectedIds((prev) =>
      prev.size === selectablePendingIds.size && selectablePendingIds.size > 0
        ? new Set()
        : new Set(selectablePendingIds),
    );
  }, [selectablePendingIds]);

  const handleAction = useCallback(async (idOrStatus: string | ManualReviewStatus, statusOrNotes?: ManualReviewStatus | string, maybeNotes?: string) => {
    // Overload: (id, status, notes?) or (status, notes?)
    let reviewToAct: typeof activeReview;
    let status: ManualReviewStatus;
    let notes: string | undefined;

    if (['approved', 'rejected', 'pending'].includes(idOrStatus)) {
      // Legacy: (status, notes?)
      reviewToAct = activeReview;
      status = idOrStatus as ManualReviewStatus;
      notes = statusOrNotes as string | undefined;
    } else {
      // New: (id, status, notes?)
      reviewToAct = allReviews.find((r) => r.id === idOrStatus) ?? null;
      status = statusOrNotes as ManualReviewStatus;
      notes = maybeNotes;
    }

    if (!reviewToAct || isProcessing) return;
    setIsProcessing(true);
    try {
      // One door (`@/lib/decisions/rowWrites`) for local + cloud. The catch is
      // the point: this used to be `try/finally` with no `catch`, so a failed
      // verdict advanced to the next review and reloaded the queue exactly as a
      // successful one did — the reviewer's only signal was the row reappearing.
      await resolveReviewRow(reviewToAct, status, notes);
      const nextPending = filteredReviews.find((r) => r.id !== reviewToAct!.id && r.status === 'pending');
      if (nextPending) setActiveReviewId(nextPending.id);
      // Refresh L0 counts + L1 page so the acted-on row leaves the list.
      reloadQueue();
    } catch (err) {
      // A lost compare-and-swap is not a failed write: the review IS decided,
      // by somebody else (Athena resolves approvals unattended). It used to
      // toast as a generic failure, which reads as "try again" on a row that
      // can no longer be decided; the Backlog already says "decided elsewhere".
      if (isDecisionConflict(err)) {
        useToastStore.getState().addToast(t.overview.dc_decided_elsewhere, 'warning');
      } else {
        toastCatch('manualReview:resolve')(err);
      }
      // Re-read regardless: a conflict means somebody else's verdict is the
      // truth, and the list must show it rather than the row we tried to write.
      reloadQueue();
    } finally { setIsProcessing(false); }
  }, [activeReview, allReviews, isProcessing, filteredReviews, reloadQueue, t]);

  // ---- Pending → the Decision Deck ----------------------------------------
  //
  // The pending filter no longer decides inline: its rows open the global
  // Decision Deck on the gates chip (see `PendingDecisionList`). The deck
  // writes through the roster's doors, so the queue re-reads when it closes.
  useReloadOnDeckClose(reloadQueue);

  const handleBulkAction = useCallback(async (status: ManualReviewStatus) => {
    setIsBulkProcessing(true);
    try {
      const ids = Array.from(selectedIds);
      // Frozen at the click: the pool writes this snapshot, never the live map.
      // A row that left the queue meanwhile is not attempted (not "approved").
      const reviews = ids.flatMap((id) => reviewMap.get(id) ?? []);
      // Bounded pool, not one invoke per row at once (bounded-fanout-commit).
      const results = await resolveInPool(reviews, (review) => resolveReviewRow(review, status));
      // `allSettled` used to be the END of it: every rejection was discarded, so
      // "50 approved" could mean 47 approved and 3 still pending — and with
      // Athena resolving approvals unattended overnight, losing a
      // compare-and-swap on part of a batch is routine, not exotic. Count them
      // and say so.
      // A lost compare-and-swap is "decided elsewhere", not "still pending".
      const { failed, decidedElsewhere } = summarizeBulkOutcome(results, isDecisionConflict);
      if (failed > 0) {
        useToastStore.getState().addToast(tx(t.overview.review.bulk_partial_failure, { count: failed }), 'warning', 4000);
      }
      if (decidedElsewhere > 0) {
        useToastStore.getState().addToast(t.overview.dc_decided_elsewhere, 'warning', 4000);
      }
      setSelectedIds(new Set());
      setConfirmAction(null);
      reloadQueue();
    } finally { setIsBulkProcessing(false); }
  }, [selectedIds, reviewMap, reloadQueue, tx, t]);

  const activeSelectionCount = useMemo(() => Array.from(selectedIds).filter((id) => selectablePendingIds.has(id)).length, [selectedIds, selectablePendingIds]);

  const { shouldAnimate } = useMotion();

  const handleSeedReview = useCallback(async () => {
    try { await seedMockManualReview(); reloadQueue(); }
    catch (err) { logger.error('Failed to seed mock review', { error: err }); }
  }, [reloadQueue]);

  // A-grade Phase 8 (2026-05-04) — on-demand stale-review GC. The same
  // sweep runs once at startup via `engine::background`, but giving the
  // user an explicit button means they don't have to restart to clear
  // accumulation from a long-running session. 7-day default mirrors the
  // backend constant — passing `null` lets the Tauri command pick.
  const [isGcing, setIsGcing] = useState(false);
  const handleGcStale = useCallback(async () => {
    if (isGcing) return;
    setIsGcing(true);
    try {
      const resolved = await gcStaleManualReviews();
      reloadQueue();
      const toastStore = useToastStore.getState();
      if (resolved > 0) {
        toastStore.addToast(tx(t.overview.review.gc_resolved, { count: resolved }), 'success', 2400);
      } else {
        toastStore.addToast(t.overview.review.gc_none, 'success', 1600);
      }
    } catch (err) {
      logger.error('Failed to GC stale reviews', { error: err });
      useToastStore.getState().addToast(t.overview.review.gc_failed, 'error', 2400);
    } finally {
      setIsGcing(false);
    }
  }, [isGcing, reloadQueue, tx, t.overview.review.gc_resolved, t.overview.review.gc_none, t.overview.review.gc_failed]);

  // Hard-delete ALL local manual reviews (confirm-gated). Distinct from the
  // "Clear stale" sweep above, which only auto-resolves old pending rows.
  // The dialog states the UNSCOPED total, read fresh when it opens, because the
  // delete spans every agent whatever the persona filter shows.
  const openDeleteAll = useCallback(async () => {
    try {
      const counts = await getManualReviewCounts();
      setDeleteAllCount(counts.total);
      setConfirmingDeleteAll(true);
    } catch (err) {
      toastCatch('ManualReviewList:deleteAllCount', 'Failed to count reviews')(err);
    }
  }, []);

  const handleDeleteAll = useCallback(async () => {
    if (isDeletingAll) return;
    setIsDeletingAll(true);
    try {
      // The backend keeps pending gates of held team assignments, so the
      // dialog count can exceed what was removed: report the real number.
      const deleted = await deleteAllManualReviews();
      useToastStore.getState().addToast(tx(t.overview.review.delete_all_done, { count: deleted }), 'success', 2400);
      reloadQueue();
    } catch (err) {
      toastCatch('ManualReviewList:deleteAll', 'Failed to delete all reviews')(err);
    } finally {
      setIsDeletingAll(false);
      setConfirmingDeleteAll(false);
    }
  }, [isDeletingAll, reloadQueue, tx, t]);

  // Per-mode shell. The GC / delete-all / seed actions and the reviews
  // subtitle describe the persona-review queue ONLY — showing them over the
  // backlog implied they acted on whatever was on screen, which they never did.
  const subtitle = mode === 'backlog'
    ? tx(t.overview.review.backlog_subtitle, { count: backlog.counts?.pending ?? 0 })
    : `${statusCounts.all} ${t.overview.review.subtitle.replace('{count}', '')} · ${statusCounts.pending ?? 0} ${t.overview.review.filter_pending.toLowerCase()}${cloudReviews.length > 0 ? ` · ${cloudReviews.length} ${t.overview.review.cloud_badge.toLowerCase()}` : ''}`;

  return (
    <ContentBox>
      <ContentHeader
        icon={<ClipboardCheck className="w-5 h-5 text-status-warning" />}
        iconColor="amber"
        title={t.overview.review.title}
        subtitle={subtitle}
        actions={mode !== 'reviews' ? undefined : (
          <div className="flex items-center gap-2">
            {/* A-grade Phase 8 — on-demand sweep. Always visible (unlike
                the dev-only seed button below) because it's idempotent
                and safe; matches the auto-aging contract that runs at
                startup. Hidden when there are zero reviews of any kind
                — nothing to clear. */}
            {statusCounts.all > 0 && (
              <Button variant="ghost" size="sm" onClick={() => void handleGcStale()} disabled={isGcing} tooltip={t.overview.review.gc_tooltip} icon={<Trash2 className="w-3.5 h-3.5" />}>
{isGcing ? t.overview.review.gc_clearing : t.overview.review.gc_clear_stale}
</Button>
            )}
            {unscopedTotal > 0 && (
              <Button variant="danger" size="icon-sm" onClick={() => void openDeleteAll()} tooltip={t.overview.review.delete_all} aria-label={t.overview.review.delete_all}>
                <Trash2 className="w-3.5 h-3.5" />
              </Button>
            )}
            {import.meta.env.DEV && (
              <Button variant="accent" tone="warning" size="sm" onClick={handleSeedReview} tooltip={t.overview.review.seed_tooltip} icon={<Plus className="w-3.5 h-3.5" />}>
{t.overview.review.mock_review}
</Button>
            )}
          </div>
        )}
      />

      <DecisionModeTabs
        mode={mode}
        onModeChange={setMode}
        counts={{
          reviews: statusCounts.pending ?? 0,
          backlog: backlog.counts?.pending ?? 0,
        }}
      />

      {mode === 'backlog' ? (
        <ContentBody flex noPadding>
          <BacklogPanel queue={backlog} />
        </ContentBody>
      ) : (
      <>
      <FilterBar<FilterStatus>
        options={(['all', 'pending', 'approved', 'rejected', 'resolved'] as FilterStatus[]).map((id) => ({
          id, label: reviewStatusLabel(t, id), badge: statusCounts[id] ?? 0,
        }))}
        value={filter} onChange={setFilter} badgeStyle="paren" layoutIdPrefix="review-filter"
        trailing={
          <ReviewFilterTrailing
            isCloudConnected={isCloudConnected}
            sourceFilter={sourceFilter}
            onSourceFilterChange={setSourceFilter}
            selectedPersonaId={selectedPersonaId}
            onPersonaChange={setSelectedPersonaId}
            personas={personas}
            selectablePendingCount={selectablePendingIds.size}
            activeSelectionCount={activeSelectionCount}
            onToggleSelectAll={toggleSelectAll}
          />
        }
      />

      <ContentBody flex>
        {/* Loading choreography (docs/design/overview-loading.md): the ghost
            state is NOT part of the filter-view AnimatePresence below — a
            fetch never wait-swaps against real content. It renders only when
            the row region would otherwise be empty while a fetch is in
            flight; the moment data lands it's replaced on the same frame. */}
        {queueView === 'ghost' ? (
          <ReviewGhostRows />
        ) : (
        <AnimatePresence mode="wait">
        {queueView === 'error' ? (
          <motion.div
            key="error"
            className="flex-1 flex items-center justify-center p-6"
            variants={shouldAnimate ? dashboardItem : undefined}
            initial={shouldAnimate ? "hidden" : false}
            animate="show"
            exit={shouldAnimate ? "exit" : undefined}
          >
            <InlineErrorBanner
              className="w-full max-w-md"
              title={t.overview.review.load_failed_title}
              message={reviewQueue.error ?? t.common.unknown_error}
              onRetry={reloadQueue}
            />
          </motion.div>
        ) : queueView === 'empty' || queueView === 'caught-up' || queueView === 'no-match' ? (
          <motion.div
            key={queueView}
            data-testid={`review-queue-${queueView}`}
            className="flex-1 flex items-center justify-center p-6"
            variants={shouldAnimate ? dashboardItem : undefined}
            initial={shouldAnimate ? "hidden" : false}
            animate="show"
            exit={shouldAnimate ? "exit" : undefined}
          >
            <IllustrationEmptyState
              motif="approval"
              content={queueView === 'caught-up' ? {
                icon: CheckCircle2,
                title: t.overview.review.caught_up_title,
                subtitle: t.overview.review.caught_up_subtitle,
              } : queueView === 'no-match' ? {
                icon: FilterX,
                title: tx(t.overview.review.no_match_title, { filter: reviewStatusLabel(t, filter) }),
                subtitle: t.overview.review.no_match_subtitle,
                action: { label: t.overview.review.clear_filters, onClick: clearFilters, icon: FilterX },
              } : {
                icon: ClipboardCheck,
                title: t.overview.review.empty_title,
                subtitle: t.overview.review.empty_subtitle,
                action: { label: t.overview.dashboard.create_persona, onClick: () => useSystemStore.getState().setSidebarSection('personas'), icon: Plus },
                secondaryAction: { label: t.overview.dashboard.from_templates, onClick: () => useSystemStore.getState().setSidebarSection('design-reviews'), icon: BookOpen },
              }}
            />
          </motion.div>
        ) : filter === 'pending' ? (
          <motion.div
            key="pending"
            className="flex-1 min-h-0 flex flex-col"
            variants={shouldAnimate ? dashboardItem : undefined}
            initial={shouldAnimate ? "hidden" : false}
            animate="show"
            exit={shouldAnimate ? "exit" : undefined}
          >
            <PendingDecisionList
              reviews={filteredReviews}
              pendingTotal={statusCounts.pending ?? 0}
              selectedIds={selectedIds}
              onToggleSelect={toggleSelect}
              sentinelRef={reviewQueue.sentinelRef}
              hasMore={reviewQueue.hasMore}
            />
          </motion.div>
        ) : (
          <motion.div
            key={`inbox-${filter}`}
            className="flex-1 min-h-0 flex flex-col"
            variants={shouldAnimate ? dashboardItem : undefined}
            initial={shouldAnimate ? "hidden" : false}
            animate="show"
            exit={shouldAnimate ? "exit" : undefined}
          >
            <ReviewInboxPanel
              filteredReviews={filteredReviews}
              revealKey={`${filter}|${sourceFilter}|${selectedPersonaId}`}
              activeReviewId={activeReviewId}
              activeReview={activeReview}
              selectedIds={selectedIds}
              isProcessing={isProcessing}
              onSelectReview={setActiveReviewId}
              onToggleSelect={toggleSelect}
              onAction={handleAction}
              sentinelRef={reviewQueue.sentinelRef}
              hasMore={reviewQueue.hasMore}
              loadingMore={reviewQueue.loadingMore}
            />
          </motion.div>
        )}
        </AnimatePresence>
        )}
      </ContentBody>

      {/* Bulk selection belongs to the reviews queue only — the backlog has
          its own selection model. */}
      <BulkActionBar
        activeSelectionCount={activeSelectionCount}
        confirmAction={confirmAction}
        isBulkProcessing={isBulkProcessing}
        onConfirmAction={setConfirmAction}
        onBulkAction={handleBulkAction}
        onDeselect={() => setSelectedIds(new Set())}
      />
      </>
      )}

      {confirmingDeleteAll && (
        <ConfirmDialog
          danger
          title={t.overview.review.delete_all_confirm_title}
          body={tx(t.overview.review.delete_all_confirm_body_all_agents, { count: deleteAllCount })}
          confirmLabel={t.overview.review.delete_all_confirm_cta}
          onConfirm={handleDeleteAll}
          onCancel={() => setConfirmingDeleteAll(false)}
        />
      )}
    </ContentBox>
  );
}

// ---------------------------------------------------------------------------
// ReviewGhostRows — calm ghost rows for the ONLY moment the review-queue body
// has nothing to show (a fetch with a cold store / empty filter context).
//
// Each ghost enters via `animate-fade-in` (150ms, fill-mode: both) behind a
// staggered animation-delay starting at 120ms — `both` holds opacity 0 through
// the delay, so a fetch that resolves quickly never paints a single ghost.
// The delay IS the anti-flash: no timers, no minimum display, and real content
// (the focus flow or the inbox panel) replaces this on the very frame data
// arrives — no gate, no held content. No `animate-pulse`, ever: the entrance
// stagger is the only motion. Row height mirrors the 84px review-card
// silhouette the old skeleton approximated.
// ---------------------------------------------------------------------------

const REVIEW_GHOST_BAR = 'rounded-interactive bg-surface-2';
/** Deterministic width variation so ghosts read as review cards, not a barcode. */
const REVIEW_GHOST_TITLE_WIDTHS = ['w-48', 'w-36', 'w-44', 'w-40'];

function ReviewGhostRows() {
  return (
    <div className="flex-1 min-h-0 overflow-hidden" aria-hidden="true">
      {Array.from({ length: 8 }).map((_, i) => {
        const titleW = REVIEW_GHOST_TITLE_WIDTHS[i % REVIEW_GHOST_TITLE_WIDTHS.length];
        const delay = `${120 + i * 35}ms`;
        return (
          <div
            key={i}
            className="flex items-center gap-3 px-4 border-b border-hair animate-fade-in"
            style={{ height: 84, animationDelay: delay }}
          >
            {/* persona icon */}
            <span className="w-8 h-8 rounded-full bg-primary/[0.06] flex-shrink-0" />
            <div className="flex-1 min-w-0 space-y-1.5">
              {/* title bar */}
              <span className={`block h-3.5 ${titleW} max-w-full ${REVIEW_GHOST_BAR}`} />
              {/* description bar */}
              <span className={`block h-2.5 w-2/3 max-w-[280px] ${REVIEW_GHOST_BAR}`} />
              {/* severity chip */}
              <div className="flex items-center gap-1.5">
                <span className="inline-block h-2.5 w-2.5 rounded-interactive bg-primary/[0.06]" />
                <span className="h-2.5 w-14 rounded-interactive bg-surface-2" />
              </div>
            </div>
            {/* action-strip bars (approve / reject) */}
            <div className="flex items-center gap-1.5 flex-shrink-0">
              <span className="h-6 w-14 rounded-card bg-primary/[0.06]" />
              <span className="h-6 w-14 rounded-card bg-primary/[0.06]" />
            </div>
          </div>
        );
      })}
    </div>
  );
}
