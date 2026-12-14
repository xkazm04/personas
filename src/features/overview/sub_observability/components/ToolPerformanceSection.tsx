/**
 * Observability, layer 2: tool latency and reliability over the page's window, from
 * `get_tool_performance_summary`, read up to the backend's range (the busiest 50 tools). A row's
 * Mark is its error rate, the tool type filters, every column sorts (most runs first). A full read
 * says in the meta that quieter tools beyond the cap are not shown.
 *
 * The read itself moved to `libs/useToolPerformance` on 2026-10-04: the dashboard calls it once
 * and hands the result to the layer-1 card and to this section, so the card's figure and the
 * table are one read and the card never waits on this section to mount.
 */
import { memo, useMemo, useState } from 'react';
import { Numeric } from '@/features/shared/components/display/Numeric';
import { DataTable, Section, Segmented, Toolbar, type Tone, type Glyph, type TableRow } from '@/features/shared/components/kit';
import { useTranslation } from '@/i18n/useTranslation';
import { isToolReadCapped, TOOL_PERFORMANCE_LIMIT, type ToolPerformance } from '../libs/useToolPerformance';

type Col = 'tool' | 'runs' | 'avg' | 'max' | 'err';

function errorMark(rate: number): { tone: Tone; glyph: Glyph } {
  if (rate === 0) return { tone: 'success', glyph: 'hollow' };
  if (rate < 0.05) return { tone: 'warning', glyph: 'soft' };
  return { tone: 'error', glyph: 'solid' };
}

export const ToolPerformanceSection = memo(function ToolPerformanceSection({ perf }: { perf: ToolPerformance }) {
  const { t, tx, language } = useTranslation();
  const wd = t.overview.widgets;
  const { rows, loading, failed } = perf;
  const [type, setType] = useState('all');

  const types = useMemo(() => [...new Set(rows.map((r) => r.tool_type))].sort((a, b) => a.localeCompare(b)), [rows]);
  const shown = useMemo(
    () => rows.filter((r) => type === 'all' || r.tool_type === type),
    [rows, type],
  );
  const table: Array<TableRow<Col>> = shown.map((r) => {
    const runs = Number(r.total_runs);
    const errors = Number(r.error_runs);
    const rate = runs ? errors / runs : 0;
    return {
      id: `${r.tool_type}:${r.tool_name}`,
      sort: { tool: r.tool_name, runs, avg: r.avg_duration_ms, max: r.max_duration_ms == null ? null : Number(r.max_duration_ms), err: rate },
      mark: { ...errorMark(rate), label: wd.tool_performance_col_errors },
      cells: {
        tool: (
          <div className="k-cell2">
            <span className="k-row__name typo-code k-strong">{r.tool_name}</span>
            <span className="k-row__meta typo-caption">{r.tool_type}</span>
          </div>
        ),
        runs: <span className="typo-data k-regular"><Numeric value={runs} unit="count" /></span>,
        avg: <span className="typo-data k-regular"><Numeric value={r.avg_duration_ms ?? null} unit="ms" /></span>,
        max: <span className="typo-data k-regular"><Numeric value={r.max_duration_ms == null ? null : Number(r.max_duration_ms)} unit="ms" /></span>,
        err: (
          <span className={`typo-data k-regular ${errors ? '' : 'k-quiet'}`}>
            <Numeric value={errors} unit="count" />{errors > 0 && <span className="k-quiet"> · <Numeric value={rate} unit="ratio" precision={1} /></span>}
          </span>
        ),
      },
    };
  });

  return (
    <Section id="s-obs-tools" title={wd.tool_performance} count={rows.length || undefined} meta={isToolReadCapped(rows) ? tx(wd.tool_performance_capped, { count: TOOL_PERFORMANCE_LIMIT }) : wd.tool_performance_subtitle}>
      {types.length > 1 && (
        <Toolbar label={wd.tool_performance}>
          <Segmented
            label={wd.tool_performance_col_tool}
            value={type}
            onChange={setType}
            options={[{ v: 'all', label: t.common.all, count: rows.length }, ...types.map((x) => ({ v: x, label: x, count: rows.filter((r) => r.tool_type === x).length }))]}
          />
        </Toolbar>
      )}
      <DataTable<Col>
        label={wd.tool_performance}
        loading={loading && rows.length === 0}
        cols={[
          { key: 'tool', label: wd.tool_performance_col_tool, sortable: 'asc' },
          { key: 'runs', label: wd.tool_performance_col_runs, num: true, sortable: 'desc' },
          { key: 'avg', label: wd.tool_performance_col_avg, num: true, sortable: 'desc' },
          { key: 'max', label: wd.tool_performance_col_max, num: true, sortable: 'desc' },
          { key: 'err', label: wd.tool_performance_col_errors, num: true, sortable: 'desc' },
        ]}
        defaultSort={{ key: 'runs', dir: 'desc' }}
        locale={language}
        rows={failed ? [] : table}
        empty={failed ? { title: t.overview.chart_error.chart_unavailable, tone: 'warning' } : { title: wd.tool_performance_empty }}
      />
    </Section>
  );
});
