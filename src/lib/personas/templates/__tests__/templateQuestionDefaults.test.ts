// @vitest-environment node
import { describe, it, expect } from 'vitest';
import { isOverlayFilename } from '../templateOverlays';
import { getTemplateCatalogStatus, invalidateTemplateCatalog } from '../templateCatalog';

/**
 * Recurrence gate for "a pre-filled answer no option carries".
 *
 * A closed-select adoption question seeds its `default` verbatim
 * (ChronologyAdoptionView, PresetQuestionnaireForm). When that string is not
 * one of the question's own `options`, the user sees an answer no option shows
 * as selected - a native <select> even displays the FIRST option while the
 * applied value stays the default - and accepting it configures the persona
 * with a string no option carries. Four built-in templates shipped exactly that
 * after a de-branding pass rewrote the defaults and not the options.
 *
 * Scope, stated: a question is CLOSED when it has a non-empty `options` list and
 * neither a `dynamic_source` (its options arrive at run time) nor
 * `allow_custom` (any typed value is legal) - the same rule the server's
 * adoption-answer check uses (`closed_option_set` in the engine crate's
 * adoption_answers.rs). An empty default means "no pre-fill" and is
 * allowed. A `multi_select` default is a comma-joined list; every part must be
 * an option.
 */

// Same glob the catalog loads (templateCatalog.ts), eagerly: every canonical
// built-in template, no `_` working dirs, no per-language overlays.
const modules = import.meta.glob<unknown>(
  [
    '../../../../../scripts/templates/**/*.json',
    '!../../../../../scripts/templates/_*/**',
    '!../../../../../scripts/templates/**/_*.json',
  ],
  { eager: true, import: 'default' },
);

const templates = Object.entries(modules)
  .filter(([path]) => !isOverlayFilename(path.slice(path.lastIndexOf('/') + 1)))
  .map(([path, json]) => ({ relPath: path.slice(path.indexOf('/scripts/templates/') + 19), json }));

interface QuestionLike {
  id?: unknown;
  type?: unknown;
  options?: unknown;
  default?: unknown;
  dynamic_source?: unknown;
  allow_custom?: unknown;
}

/** The select kinds this gate checks, each with how its default splits into option values. */
const DEFAULT_PARTS: Record<string, (def: string) => string[]> = {
  select: (def) => [def],
  multi_select: (def) => def.split(',').map((s) => s.trim()),
};

/** Every pre-filled default of a closed select that is not among its options. */
function defaultsOutsideOptions(template: unknown): Array<{ id: string; default: string }> {
  // A template JSON is authored data: read the one field this check needs
  // defensively rather than trusting the TemplateCatalogEntry type.
  const payload = (template as { payload?: { adoption_questions?: unknown } } | null)?.payload;
  const questions = Array.isArray(payload?.adoption_questions) ? (payload.adoption_questions as QuestionLike[]) : [];
  const out: Array<{ id: string; default: string }> = [];
  for (const q of questions) {
    const toParts = DEFAULT_PARTS[String(q.type)];
    if (!toParts) continue;
    if (!Array.isArray(q.options) || q.options.length === 0 || q.dynamic_source || q.allow_custom) continue;
    if (q.default == null || q.default === '') continue;
    const options = new Set(q.options.map(String));
    const def = String(q.default);
    if (!toParts(def).every((p) => options.has(p))) out.push({ id: String(q.id), default: def });
  }
  return out;
}

describe('built-in template question defaults', () => {
  it('the glob found the built-in catalog (a zero here means the check looked at nothing)', () => {
    expect(templates.length).toBeGreaterThanOrEqual(40);
    const closed = templates.flatMap(({ json }) => {
      const qs = (json as { payload?: { adoption_questions?: QuestionLike[] } }).payload?.adoption_questions ?? [];
      return qs.filter((q) => Array.isArray(q.options) && q.options.length > 0 && q.default);
    });
    expect(closed.length).toBeGreaterThan(100);
  });

  it.each(templates.map((t) => [t.relPath, t.json] as const))(
    '%s: every pre-filled default is one of its own options',
    (_relPath, json) => {
      expect(defaultsOutsideOptions(json)).toEqual([]);
    },
  );

  it('the check fails on a broken fixture and accepts a valid multi_select', () => {
    const fixture = {
      payload: {
        adoption_questions: [
          { id: 'bad', type: 'select', options: ['Send a Slack alert'], default: 'Send a messaging alert' },
          { id: 'ok', type: 'select', options: ['A', 'B'], default: 'B' },
          { id: 'multi_ok', type: 'multi_select', options: ['X', 'Y', 'Z'], default: 'X, Z' },
          { id: 'multi_bad', type: 'multi_select', options: ['X', 'Y'], default: 'X, W' },
          { id: 'dynamic', type: 'select', options: ['A'], default: 'Q', dynamic_source: { operation: 'list' } },
          { id: 'open', type: 'select', options: [], default: '#any-channel' },
          { id: 'custom', type: 'select', options: ['A'], default: 'typed', allow_custom: true },
          { id: 'no_prefill', type: 'select', options: ['A'], default: '' },
        ],
      },
    };
    expect(defaultsOutsideOptions(fixture).map((m) => m.id)).toEqual(['bad', 'multi_bad']);
  });
});

describe('built-in template catalog load', () => {
  // A template edited without regenerating templateChecksums.ts is silently
  // skipped at load. Assert the count, not just "non-empty".
  it('loads every canonical template with no skips', async () => {
    invalidateTemplateCatalog();
    const result = await getTemplateCatalogStatus();
    expect(result.skipped).toEqual([]);
    expect(result.status).toBe('ok');
    expect(result.templates).toHaveLength(templates.length);
  });
});
