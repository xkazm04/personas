// Editing a whitelisted site: the draft the modal holds and the writes a save
// turns into. Before spark server-control these were three controls that each
// wrote on change (the Detail layout's Sign in and Policy tabs); folding them
// into the modal made them a draft with one Save, so the writes are planned
// here, as a pure diff against the stored row, and only what changed is sent.
//
// TIGHTEN-ONLY, BY CONSTRUCTION. An override is either set to `gated` or
// cleared. Rust refuses every other class with `refused_loosening`, so no plan
// this module produces can ask for one; clearing returns the tool to the class
// the operator-confirmed scan recorded for it (`policy::page_tool_class`; a
// tool that scan never saw stays ask-first), which is a reset, not a loosening.

import * as browserApi from '@/api/browser';

import type { BrowserSite } from '../types';

export interface SiteEditDraft {
  label: string;
  /** Raw text of the budget field. */
  budget: string;
  credentialId: string | null;
  /**
   * tool name -> forced to ask first. Lists the tools the scan found PLUS every
   * stored override: a site whose first scan is running or failed has no report
   * and a re-scan may drop a tool, and an override hidden from the editor could
   * never be cleared.
   */
  gated: Readonly<Record<string, boolean>>;
}

export type SiteWrite =
  | { kind: 'upsert'; label: string | null; budget: number | null }
  | { kind: 'credential'; credentialId: string | null }
  | { kind: 'override'; tool: string; gated: boolean };

export function draftFromSite(site: BrowserSite): SiteEditDraft {
  const gated: Record<string, boolean> = {};
  for (const tool of site.scanReport?.pageTools ?? []) gated[tool.name] = site.overrides[tool.name] === 'gated';
  for (const tool of Object.keys(site.overrides)) gated[tool] = site.overrides[tool] === 'gated';
  return { label: site.label, budget: String(site.budget), credentialId: site.credentialId, gated };
}

/** A whole number, 0 or more, written as digits only. */
export function parseBudget(raw: string): number | null {
  const text = raw.trim();
  if (!/^\d{1,9}$/.test(text)) return null;
  return Number(text);
}

/**
 * Every write that turns `site` into `draft`, TIGHTEN FIRST, LOOSEN LAST. Empty when nothing changed.
 *
 * The writes are separate commands with no transaction across them, so a save can fail partway.
 * The order is what bounds that: every write that narrows what an agent may do on the site goes
 * first (a tool forced to ask first, a lower budget, an unbound credential), a name change next,
 * and every write that widens it last (a higher budget, a newly bound or swapped credential, a
 * cleared ask-first). A save cut off after the Nth write therefore leaves the row no wider than it
 * was before the edit on any dimension already written.
 */
export function planSiteWrites(site: BrowserSite, draft: SiteEditDraft): SiteWrite[] {
  const tighten: SiteWrite[] = [];
  const neutral: SiteWrite[] = [];
  const loosen: SiteWrite[] = [];
  const clears: SiteWrite[] = [];
  const label = draft.label.trim();
  const budget = parseBudget(draft.budget);
  // A blank name is "keep what the row has", the same as the add form's
  // `label || null`: Rust shows the origin when a row has no name of its own.
  const labelChanged = label !== '' && label !== site.label;
  const budgetChanged = budget !== null && budget !== site.budget;

  for (const tool of Object.keys(draft.gated).sort()) {
    const now = site.overrides[tool] === 'gated';
    const want = draft.gated[tool] === true;
    if (now !== want) (want ? tighten : clears).push({ kind: 'override', tool, gated: want });
  }

  // One upsert carries the name and the budget together; the name never widens anything, so the
  // write sits where the budget puts it (with the tightenings for a decrease, last for an increase).
  if (labelChanged || budgetChanged) {
    const write: SiteWrite = { kind: 'upsert', label: labelChanged ? label : null, budget: budgetChanged ? budget : null };
    if (!budgetChanged) neutral.push(write);
    else if (budget !== null && budget < site.budget) tighten.push(write);
    else loosen.push(write);
  }

  // Unbinding takes a login away; binding one, or swapping to another, hands one out.
  if (draft.credentialId !== site.credentialId) {
    const write: SiteWrite = { kind: 'credential', credentialId: draft.credentialId };
    if (draft.credentialId === null) tighten.push(write);
    else loosen.push(write);
  }

  // A cleared ask-first is the widest of the three widenings, so it goes very last.
  return [...tighten, ...neutral, ...loosen, ...clears];
}

/** Send the planned writes in order (the plan's order is the safety property; never reorder or parallelise). Answers with the last stored row, or null when nothing was sent. */
export async function applySiteWrites(origin: string, writes: readonly SiteWrite[]): Promise<BrowserSite | null> {
  let row: BrowserSite | null = null;
  for (const write of writes) {
    if (write.kind === 'upsert') {
      row = await browserApi.upsertSite({ origin, label: write.label, enabled: null, budget: write.budget, createdBy: null });
    } else if (write.kind === 'credential') {
      row = await browserApi.bindSiteCredential(origin, write.credentialId);
    } else {
      row = await browserApi.setSiteOverride(origin, write.tool, write.gated ? 'gated' : null);
    }
  }
  return row;
}
