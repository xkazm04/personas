/**
 * The B/1 keymap as a pure reducer: (ui state, key, view) -> (next ui state,
 * the one intent to run). The hook that listens to the window only routes keys
 * here, and never from an input, so typing a direction can not trigger a pick.
 */
import type { RowView, StandupView } from './types';

export type Zoom = 'today' | '12d';

export interface UiState {
  /** Index into `view.rows`. */
  sel: number;
  /** Key of the row whose direction is being typed. */
  typing: string | null;
  /** The decision modal is open on the selected row. */
  decide: boolean;
  dossier: boolean;
  rules: boolean;
  keys: boolean;
  /** The go-gate's confirm is open: G opened it, Enter arms, Escape cancels. */
  confirmArm: boolean;
  zoom: Zoom;
}

export type Intent =
  | { type: 'pick'; row: RowView; index: number }
  | { type: 'skip'; row: RowView }
  | { type: 'undo'; row: RowView }
  | { type: 'accept'; row: RowView }
  | { type: 'talk'; row: RowView }
  | { type: 'arm' }
  | { type: 'amend' };

export const INITIAL_UI: UiState = { sel: 0, typing: null, decide: false, dossier: false, rules: false, keys: false, confirmArm: false, zoom: 'today' };

/** A plan with nothing decided has nothing to arm (the confirm says so). */
export function canArm(view: StandupView): boolean {
  return view.life === 'decide' && view.plannedDirections > 0;
}

/** A row still waiting for the operator's call. */
export function isOpen(row: RowView): boolean {
  return row.state === 'proposed' || row.state === 'blank';
}

/** After a decision, jump to the next open row below (B/1's "the cursor jumps on"). */
export function nextOpen(view: StandupView, from: number): number {
  for (let i = from + 1; i < view.rows.length; i++) if (isOpen(view.rows[i]!)) return i;
  return Math.min(view.rows.length - 1, from + 1);
}

export function clampSel(sel: number, view: StandupView): number {
  return Math.max(0, Math.min(sel, view.rows.length - 1));
}

/** Can this row be decided right now (draft standup, not refused, not a hold)? */
export function decidable(row: RowView | undefined, view: StandupView): row is RowView {
  return Boolean(row && view.life === 'decide' && row.itemId && row.kind !== 'hold' && row.state !== 'refused');
}

type Result = { ui: UiState; intent: Intent | null };

export function reduceKey(ui: UiState, key: string, view: StandupView): Result {
  const keep = (next: Partial<UiState>, intent: Intent | null = null): Result => ({ ui: { ...ui, ...next }, intent });
  // A modal sheet owns the keyboard (BaseModal closes itself on Escape); only "?" toggles the legend.
  if (ui.rules || ui.keys) return key === '?' && ui.keys ? keep({ keys: false }) : keep({});
  // Arming is the one irreversible press on the page, so G only opens the
  // confirm; Enter in it arms (when something is decided), Escape cancels, and
  // every other key is swallowed while it is up.
  if (ui.confirmArm) {
    if (key === 'Escape') return keep({ confirmArm: false });
    if (key === 'Enter') return canArm(view) ? keep({ confirmArm: false }, { type: 'arm' }) : keep({ confirmArm: false });
    return keep({});
  }
  const row = view.rows[ui.sel];
  const k = key.length === 1 ? key.toLowerCase() : key;
  switch (k) {
    case '?': return keep({ keys: true });
    // Escape peels one layer: the dossier, then the typed line, then the decision modal.
    case 'Escape': return ui.dossier ? keep({ dossier: false }) : ui.typing ? keep({ typing: null }) : keep({ decide: false });
    case 'j': case 'ArrowDown': return keep({ sel: clampSel(ui.sel + 1, view), typing: null });
    case 'k': case 'ArrowUp': return keep({ sel: clampSel(ui.sel - 1, view), typing: null });
    // Enter opens the decision modal on the row; inside it Enter belongs to the focused control.
    case 'Enter': return row && !ui.decide ? keep({ decide: true }) : keep({});
    case 'ArrowRight': return row ? keep({ dossier: true, decide: false }) : keep({});
    case 'ArrowLeft': return keep({ dossier: false });
    case 'z': return keep({ zoom: ui.zoom === 'today' ? '12d' : 'today' });
    case 'r': return view.id ? keep({ rules: true }) : keep({});
    case 'g': return view.life === 'decide' ? keep({ confirmArm: true, decide: false, dossier: false, typing: null }) : keep({});
    case 'n': return view.life === 'armed' || view.life === 'return' ? keep({}, { type: 'amend' }) : keep({});
    case 't': return row?.itemId && row.state !== 'refused' ? keep({}, { type: 'talk', row }) : keep({});
  }
  if (!decidable(row, view)) return keep({});
  if (/^[1-4]$/.test(k)) {
    const index = Number(k) - 1;
    if (row.kind === 'agent') return index === 0 ? keep({ sel: nextOpen(view, ui.sel) }, { type: 'accept', row }) : keep({});
    if (index >= row.proposals.length) return keep({});
    return keep({ sel: nextOpen(view, ui.sel), typing: null }, { type: 'pick', row, index });
  }
  if (k === 'e' && row.kind !== 'agent') return keep({ typing: row.key });
  if (k === 's') return keep({ sel: nextOpen(view, ui.sel) }, { type: 'skip', row });
  if (k === 'Backspace' || k === 'Delete') return keep({}, { type: 'undo', row });
  return keep({});
}
