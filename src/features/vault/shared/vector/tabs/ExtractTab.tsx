import { useState, useCallback, useEffect, useRef } from 'react';
import { Sparkles, Play } from 'lucide-react';
import Button from '@/features/shared/components/buttons/Button';
import { useTranslation } from '@/i18n/useTranslation';
import { trackInteraction } from '@/lib/analytics';
import { useTypedTauriEvent } from '@/hooks/useTauriEvent';
import { EventName } from '@/lib/eventRegistry';
import type { KnowledgeBase, KbExtractionSchema } from '@/api/vault/database/vectorKb';
// The payload of `kb-extraction-progress` is a generated contract; this file
// used to re-declare it by hand, so a Rust-side field change would have drifted
// silently instead of failing the type-check.
import type { KbExtractionProgress } from '@/lib/bindings/KbExtractionProgress';
import { KbErrorNotice } from '../KbErrorNotice';
import { kbInferSchema, kbListExtractionRuns, kbRunExtraction } from '@/api/vault/database/vectorKb';
import { SchemaEditor } from '../extract/SchemaEditor';
import { EntityTable } from '../extract/EntityTable';
import { EntityToolbar } from '../extract/EntityToolbar';
import { useEntityBrowser } from '../extract/useEntityBrowser';
import { extractMessage, silentCatch } from '@/lib/silentCatch';

/**
 * Structured-extraction tab: the two-pass flow (infer schema -> review/edit ->
 * extract) that turns the KB's prose into queryable typed rows. See
 * `../DESIGN.md` for the rationale.
 */
export function ExtractTab({ kb }: { kb: KnowledgeBase }) {
  const { t, tx } = useTranslation();
  const sh = t.vault.shared;

  const [schema, setSchema] = useState<KbExtractionSchema | null>(null);
  const [inferring, setInferring] = useState(false);
  const [progress, setProgress] = useState<KbExtractionProgress | null>(null);
  const [error, setError] = useState<string | null>(null);
  // `kb_run_extraction` returns as soon as the job is spawned, so `running`
  // (derived from the first progress event) is still false for the round trip
  // after the click. Without this latch a second click spawns a second run over
  // the same corpus, doubling the model spend and the rows written.
  const [starting, setStarting] = useState(false);

  const running = progress != null && progress.status === 'running';
  const busy = running || starting;
  const startingRef = useRef(false);

  const browser = useEntityBrowser(kb.id, kb.name);

  // Live progress for the active run; refresh the entity table when it ends.
  const onExtractionProgress = useCallback((payload: KbExtractionProgress) => {
    if (payload.kbId !== kb.id) return;
    setProgress(payload);
    if (payload.status !== 'running') {
      // A run that ends in failure carries its reason here and nowhere else:
      // the progress line below is gated on `running`, so without this the
      // run simply stops and the user is told nothing.
      if (payload.error) setError(payload.error);
      browser.reload();
    }
  }, [kb.id, browser]);
  useTypedTauriEvent(EventName.KB_EXTRACTION_PROGRESS, onExtractionProgress, 'ExtractTab:extractionProgress');

  // The terminal event is gone once the modal closes; the run ledger keeps
  // the outcome. Reopening the tab after a failed run says so without a
  // re-run. (A `running` row is not restored: a run cut off by an app exit
  // stays `running` in the ledger, and restoring it would lock Run for good.
  // A run that is really still going re-announces itself on its next event.)
  useEffect(() => {
    let cancelled = false;
    kbListExtractionRuns(kb.id)
      .then((runs) => {
        const latest = runs[0];
        if (cancelled || latest?.status !== 'failed' || !latest.errorMessage) return;
        const reason = latest.errorMessage;
        setError((prev) => prev ?? reason);
      })
      .catch(silentCatch('ExtractTab:listExtractionRuns'));
    return () => { cancelled = true; };
  }, [kb.id]);

  const handleInfer = useCallback(async () => {
    setInferring(true);
    setError(null);
    try {
      setSchema(await kbInferSchema(kb.id));
    } catch (err) {
      setError(extractMessage(err));
    } finally {
      setInferring(false);
    }
  }, [kb.id]);

  const handleRun = useCallback(async () => {
    if (!schema || startingRef.current) return;
    startingRef.current = true;
    setStarting(true);
    setError(null);
    try {
      await kbRunExtraction(kb.id, schema);
      // Extraction is the most expensive operation in this feature and nothing
      // recorded that it ever ran. Shape counts only, no corpus content.
      trackInteraction('vector_kb', 'extraction_run', `entityTypes=${schema.entities.length}`);
    } catch (err) {
      setError(extractMessage(err));
    } finally {
      startingRef.current = false;
      setStarting(false);
    }
  }, [kb.id, schema]);

  if (kb.documentCount === 0) {
    return <p className="typo-body text-foreground text-center py-16">{sh.extract_empty_kb}</p>;
  }

  return (
    <div className="p-6 space-y-4">
      <p className="typo-body text-foreground max-w-2xl">{sh.extract_intro}</p>

      {/*
        Both controls are ACTION buttons, so the busy state has to be a real
        spinner on the control itself. They used to render `LoadingSpinner`,
        which returns null — the icon vanished and nothing took its place.
        `Button loading` owns the spinner, the dim, `disabled` and `aria-busy`.
      */}
      <div className="flex items-center gap-2">
        <Button
          variant="accent"
          tone="agent"
          size="sm"
          icon={<Sparkles className="w-3.5 h-3.5" />}
          loading={inferring}
          loadingLabel={sh.extract_inferring}
          disabled={busy}
          onClick={() => void handleInfer()}
        >
          {sh.extract_infer_btn}
        </Button>

        {schema && (
          <Button
            variant="accent"
            tone="success"
            size="sm"
            icon={<Play className="w-3.5 h-3.5" />}
            loading={busy}
            loadingLabel={sh.extract_running}
            disabled={schema.entities.length === 0}
            onClick={() => void handleRun()}
          >
            {sh.extract_run_btn}
          </Button>
        )}
      </div>

      {error && <KbErrorNotice raw={error} />}

      {running && progress && (
        <p className="typo-caption text-foreground">
          {tx(sh.extract_progress, {
            done: progress.documentsDone,
            total: progress.documentsTotal,
            count: progress.entitiesFound,
          })}
        </p>
      )}

      {progress?.status === 'completed' && progress.documentsFailed > 0 && (
        <p className="typo-caption text-status-warning" data-testid="extract-partial-failure">
          {tx(sh.extract_partial_failure, {
            failed: progress.documentsFailed,
            total: progress.documentsTotal,
          })}
        </p>
      )}

      {schema && (
        <div>
          <h3 className="typo-title mb-1">{sh.extract_schema_heading}</h3>
          <p className="typo-caption text-foreground mb-2">{sh.extract_schema_hint}</p>
          <SchemaEditor schema={schema} onChange={setSchema} />
        </div>
      )}

      <EntityToolbar
        types={browser.types}
        active={browser.typeFilter}
        onSelect={browser.setTypeFilter}
        onExportCsv={() => browser.exportEntities('csv')}
        onExportJson={() => browser.exportEntities('json')}
        exportDisabled={browser.entities.length === 0}
      />

      <div className="rounded-card border border-border/30 overflow-x-auto">
        <EntityTable entities={browser.entities} isLoading={browser.isLoading} />
      </div>
    </div>
  );
}
