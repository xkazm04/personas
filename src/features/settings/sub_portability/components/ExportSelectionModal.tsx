// ExportSelectionModal — "Manifest" layout (consolidated production component).
// ---------------------------------------------------------------------------
// A near-full-app, three-pane export picker built to handpick among 100+
// personas: a scope rail (Personas / Teams / Credentials / Dev projects /
// Knowledge / Twins / Athena memory) → a search-first, filterable list → a live
// "manifest" cart that tallies exactly what ships, its encryption state, and the
// export CTA. KPIs are not a standalone scope — they ride along with their team
// via the all-or-none "Include KPI setup" control in the cart.
import ScenarioEmptyState from '@/features/shared/components/feedback/ScenarioEmptyState';
import { useMemo, useState, type ReactNode } from 'react';
import { Search, X, CheckCheck, HardDriveDownload, AlertTriangle } from 'lucide-react';
import { BaseModal } from '@/lib/ui/BaseModal';
import { useTranslation } from '@/i18n/useTranslation';
import { useExportPicker } from './export-prototype/useExportPicker';
import { ScopeRail, scopeLabelOf } from './export-prototype/ScopeRail';
import { ManifestCart } from './export-prototype/ManifestCart';
import {
  PersonaPickRow,
  TeamPickRow,
  CredentialRow,
  ProjectPickRow,
  WorkspacePickRow,
  TwinPickRow,
  AthenaTierPickRow,
} from './export-prototype/rows';
import type { ExportKind, OnExport } from './export-prototype/types';
import Button from '@/features/shared/components/buttons/Button';

interface ExportSelectionModalProps {
  isOpen: boolean;
  onClose: () => void;
  onExport: OnExport;
  exporting: boolean;
}

type PersonaFilter = 'all' | 'teamed' | 'unteamed' | 'enabled' | 'starred';

export function ExportSelectionModal({ isOpen, onClose, onExport, exporting }: ExportSelectionModalProps) {
  const { t, tx } = useTranslation();
  const s = t.settings.portability;
  const p = s.proto;
  const picker = useExportPicker(isOpen, onExport);
  const { inv } = picker;

  const [scope, setScope] = useState<ExportKind>('personas');
  const [query, setQuery] = useState('');
  const [personaFilter, setPersonaFilter] = useState<PersonaFilter>('all');
  const q = query.trim().toLowerCase();

  // Filtered ids for the active scope (drives "select shown" + the list).
  // Exhaustive switch: the previous ternary chain fell through to credentials,
  // so a new ExportKind would have silently filtered the wrong collection.
  const shownIds = useMemo((): string[] => {
    switch (scope) {
      case 'personas':
        return inv.personas
          .filter((person) => {
            const teams = inv.personaTeams.get(person.id) ?? [];
            if (personaFilter === 'teamed' && teams.length === 0) return false;
            if (personaFilter === 'unteamed' && teams.length > 0) return false;
            if (personaFilter === 'enabled' && !person.enabled) return false;
            if (personaFilter === 'starred' && !person.starred) return false;
            if (!q) return true;
            return (
              person.name.toLowerCase().includes(q) ||
              (person.description ?? '').toLowerCase().includes(q) ||
              (person.model_profile ?? '').toLowerCase().includes(q) ||
              teams.some((tm) => tm.name.toLowerCase().includes(q))
            );
          })
          .map((x) => x.id);
      case 'teams':
        return inv.teams.filter((tm) => !q || tm.name.toLowerCase().includes(q)).map((x) => x.id);
      case 'credentials':
        return inv.credentials
          .filter((c) => !q || c.name.toLowerCase().includes(q) || c.serviceType.toLowerCase().includes(q))
          .map((x) => x.id);
      case 'projects':
        return inv.projects
          .filter((pr) => !q || pr.name.toLowerCase().includes(q) || pr.root_path.toLowerCase().includes(q))
          .map((x) => x.id);
      case 'knowledge':
        return inv.workspaces.filter((w) => !q || w.name.toLowerCase().includes(q)).map((x) => x.id);
      case 'twins':
        return inv.twins
          .filter(
            (tw) =>
              !q ||
              tw.name.toLowerCase().includes(q) ||
              (tw.role ?? '').toLowerCase().includes(q) ||
              tw.slug.toLowerCase().includes(q),
          )
          .map((x) => x.id);
      case 'athena':
        // Two synthetic tier rows — matched on the tier id so the search box
        // still narrows ("core" / "learned") instead of doing nothing.
        return inv.athenaTiers.filter((tier) => !q || tier.id.includes(q)).map((x) => x.id);
      default: {
        const _exhaustive: never = scope;
        return _exhaustive;
      }
    }
  }, [scope, q, personaFilter, inv]);

  const shownSet = useMemo(() => new Set(shownIds), [shownIds]);
  const allShownSelected = shownIds.length > 0 && shownIds.every((id) => picker.isSelected(scope, id));

  // Row renderer per scope. Also an exhaustive switch — the old ternary chain
  // ended in the credential list, so an unhandled scope rendered credentials.
  const renderRows = (): ReactNode => {
    switch (scope) {
      case 'personas':
        return inv.personas
          .filter((person) => shownSet.has(person.id))
          .map((person) => (
            <PersonaPickRow
              key={person.id}
              persona={person}
              teams={inv.personaTeams.get(person.id) ?? []}
              selected={picker.isSelected('personas', person.id)}
              onToggle={() => picker.toggle('personas', person.id)}
            />
          ));
      case 'teams':
        return inv.teams
          .filter((tm) => shownSet.has(tm.id))
          .map((tm) => (
            <TeamPickRow
              key={tm.id}
              team={tm}
              memberCount={inv.teamMemberCount.get(tm.id) ?? 0}
              kpiCount={inv.teamKpiCount.get(tm.id) ?? 0}
              offTrackCount={inv.teamOffTrackCount.get(tm.id) ?? 0}
              selected={picker.isSelected('teams', tm.id)}
              onToggle={() => picker.toggle('teams', tm.id)}
            />
          ));
      case 'credentials':
        return inv.credentials
          .filter((c) => shownSet.has(c.id))
          .map((c) => (
            <CredentialRow
              key={c.id}
              credential={c}
              selected={picker.isSelected('credentials', c.id)}
              onToggle={() => picker.toggle('credentials', c.id)}
            />
          ));
      case 'projects':
        return inv.projects
          .filter((pr) => shownSet.has(pr.id))
          .map((pr) => (
            <ProjectPickRow
              key={pr.id}
              project={pr}
              selected={picker.isSelected('projects', pr.id)}
              onToggle={() => picker.toggle('projects', pr.id)}
            />
          ));
      case 'knowledge':
        return inv.workspaces
          .filter((w) => shownSet.has(w.id))
          .map((w) => (
            <WorkspacePickRow
              key={w.id}
              workspace={w}
              selected={picker.isSelected('knowledge', w.id)}
              onToggle={() => picker.toggle('knowledge', w.id)}
            />
          ));
      case 'twins':
        return inv.twins
          .filter((tw) => shownSet.has(tw.id))
          .map((tw) => (
            <TwinPickRow
              key={tw.id}
              twin={tw}
              factCount={inv.twinFactCount.get(tw.id)}
              selected={picker.isSelected('twins', tw.id)}
              onToggle={() => picker.toggle('twins', tw.id)}
            />
          ));
      case 'athena':
        return inv.athenaTiers
          .filter((tier) => shownSet.has(tier.id))
          .map((tier) => (
            <AthenaTierPickRow
              key={tier.id}
              tier={tier}
              selected={picker.isSelected('athena', tier.id)}
              onToggle={() => picker.toggle('athena', tier.id)}
            />
          ));
      default: {
        const _exhaustive: never = scope;
        return _exhaustive;
      }
    }
  };

  const filterChips: { key: PersonaFilter; label: string }[] = [
    { key: 'all', label: p.filter_all },
    { key: 'teamed', label: p.filter_teamed },
    { key: 'unteamed', label: p.filter_unteamed },
    { key: 'enabled', label: p.filter_enabled },
    { key: 'starred', label: p.filter_starred },
  ];

  return (
    <BaseModal
      isOpen={isOpen}
      onClose={onClose}
      titleId="export-selection-title"
      maxWidthClass="max-w-[1600px]"
      staggerChildren={false}
      panelClassName="relative w-full flex flex-col h-[88vh] bg-background rounded-card shadow-elevation-4 overflow-hidden border border-hair"
    >
      {/* Header */}
      <div className="flex items-center justify-between gap-4 px-6 py-4 border-b border-hair flex-shrink-0">
        <div className="flex items-center gap-3 min-w-0">
          <span className="w-9 h-9 rounded-card flex items-center justify-center bg-status-success/10 text-status-success flex-shrink-0">
            <HardDriveDownload className="w-4.5 h-4.5" />
          </span>
          <div className="min-w-0">
            <h2 id="export-selection-title" className="typo-heading-lg text-foreground">
              {s.export_title}
            </h2>
            <p className="typo-caption text-foreground">{s.export_subtitle}</p>
          </div>
        </div>
        <Button
          type="button"
          onClick={onClose}
          aria-label={s.close}
          variant="ghost"
          size="icon-sm"
        >
          <X className="w-5 h-5" />
        </Button>
      </div>

      {/* A scope whose read failed is named here, beside everything the export
          would ship, so an incomplete backup is never produced silently. */}
      {inv.failedScopes.length > 0 && (
        <div
          role="alert"
          data-testid="portability-failed-scopes"
          className="flex items-center gap-3 px-6 py-2.5 border-b border-hair bg-status-error/5 flex-shrink-0"
        >
          <AlertTriangle className="w-4 h-4 text-status-error flex-shrink-0" aria-label={p.inventory_failed_title} />
          <p className="typo-body text-foreground flex-1 min-w-0">
            {tx(p.inventory_failed_detail, { scopes: inv.failedScopes.map((k) => scopeLabelOf(p, k)).join(', ') })}
          </p>
          <Button
            type="button"
            onClick={() => { for (const k of inv.failedScopes) picker.retry(k); }}
            data-testid="portability-retry-failed"
            variant="secondary"
            size="xs"
          >
            {t.common.retry}
          </Button>
        </div>
      )}

      <div className="flex flex-1 min-h-0">
        <ScopeRail scope={scope} onScope={(k) => { setScope(k); setQuery(''); }} picker={picker} />

        {/* Picker list */}
        <div className="flex-1 min-w-0 flex flex-col">
          <div className="px-4 pt-3 pb-2.5 border-b border-primary/8 space-y-2.5 flex-shrink-0">
            <div className="relative">
              <Search className="absolute left-3 top-1/2 -translate-y-1/2 w-4 h-4 text-foreground" />
              <input
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                placeholder={p.search_placeholder}
                aria-label={p.search_placeholder}
                className="w-full pl-9 pr-9 py-2 rounded-card border border-hair bg-surface-1 typo-body text-foreground placeholder:text-ink-3 outline-none focus-visible:border-primary/30"
              />
              {query && (
                <Button
                  type="button"
                  onClick={() => setQuery('')}
                  aria-label={s.cancel}
                  variant="ghost"
                  size="icon-sm"
                  className="absolute right-2.5 top-1/2"
                >
                  <X className="w-4 h-4" />
                </Button>
              )}
            </div>
            <div className="flex items-center gap-2 flex-wrap">
              {scope === 'personas' &&
                filterChips.map((chip) => (
                  <Button
                    type="button"
                    key={chip.key}
                    onClick={() => setPersonaFilter(chip.key)}
                    variant={personaFilter === chip.key ? 'accent' : 'secondary'}
                    tone={personaFilter === chip.key ? 'highlight' : undefined}
                    size="xs"
                  >
                    {chip.label}
                  </Button>
                ))}
              <span className="ml-auto typo-caption text-foreground tabular-nums">
                {tx(p.results_count, { count: shownIds.length })}
              </span>
              <Button
                type="button"
                onClick={() => picker.setMany(scope, shownIds, !allShownSelected)}
                disabled={shownIds.length === 0}
                data-testid="portability-select-filtered"
                variant="ghost"
                size="xs"
                icon={<CheckCheck className="w-3.5 h-3.5" />}
              >
                {allShownSelected
                  ? tx(p.deselect_filtered, { count: shownIds.length })
                  : tx(p.select_filtered, { count: shownIds.length })}
              </Button>
            </div>
          </div>

          <div className="flex-1 overflow-y-auto px-3 py-2 space-y-0.5">
            {inv.pending[scope] && shownIds.length === 0 ? (
              <ExportListGhostRows />
            ) : inv.failed[scope] && shownIds.length === 0 ? (
              <ScenarioEmptyState
                icon={AlertTriangle}
                size="sm"
                title={p.inventory_failed_title}
                description={tx(p.inventory_failed_detail, { scopes: scopeLabelOf(p, scope) })}
                action={{ label: t.common.retry, onClick: () => picker.retry(scope) }}
              />
            ) : shownIds.length === 0 ? (
              <ScenarioEmptyState art="search" size="sm" title={p.no_results_title} description={p.no_results_hint} />
            ) : (
              renderRows()
            )}
          </div>
        </div>

        <ManifestCart picker={picker} exporting={exporting} onCancel={onClose} />
      </div>
    </BaseModal>
  );
}

const GHOST_BAR = 'rounded-interactive bg-primary/[0.06]';

/** Geometry-matched placeholder for a pick row. Delayed CSS so a fast list
 *  IPC never paints a ghost. */
function ExportListGhostRows() {
  return (
    <div className="space-y-0.5" aria-hidden="true">
      {[0, 1, 2, 3, 4].map((i) => (
        <div
          key={i}
          className="flex items-center gap-3 px-3 py-2.5 rounded-card animate-fade-in"
          style={{ animationDelay: `${120 + i * 35}ms` }}
        >
          <span className={`h-4 w-4 flex-shrink-0 ${GHOST_BAR}`} />
          <span className={`h-8 w-8 rounded-card flex-shrink-0 ${GHOST_BAR}`} />
          <span className={`h-3.5 w-40 ${GHOST_BAR}`} />
        </div>
      ))}
    </div>
  );
}
