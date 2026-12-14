import type { AgentIR } from '@/lib/types/designTypes';
import type { WorkflowPlatform } from '@/lib/personas/parsers/workflowDetector';
import type { N8nImportAction, N8nImportState } from '../hooks/useN8nImportReducer';
import { normalizeDraftFromUnknown } from '../hooks/n8nTypes';
import { buildToolGuidance, toolGuidanceLabels } from '@/lib/personas/parsers/workflowPipeline';
import { checkStepPrecondition } from './navigationReducer';

// -- Session / Upload State Slice --

export interface SessionState {
  sessionId: string | null;
  rawWorkflowJson: string;
  workflowName: string;
  platform: WorkflowPlatform;
  error: string | null;
  sessionWarning: string | null;
  parsedResult: AgentIR | null;
  selectedToolIndices: Set<number>;
  selectedTriggerIndices: Set<number>;
  selectedConnectorNames: Set<string>;
  confirming: boolean;
  created: boolean;
  /** True when platform was guessed and user should confirm */
  platformNeedsConfirmation: boolean;
  /** Confidence level of platform detection */
  detectedConfidence: 'high' | 'medium' | 'low';
}

export const INITIAL_SESSION: SessionState = {
  sessionId: null,
  rawWorkflowJson: '',
  workflowName: '',
  platform: 'n8n',
  error: null,
  sessionWarning: null,
  parsedResult: null,
  selectedToolIndices: new Set(),
  selectedTriggerIndices: new Set(),
  selectedConnectorNames: new Set(),
  confirming: false,
  created: false,
  platformNeedsConfirmation: false,
  detectedConfidence: 'high',
};

// -- Helpers --

function toggleInSet<T>(set: Set<T>, value: T): Set<T> {
  const next = new Set(set);
  if (next.has(value)) next.delete(value);
  else next.add(value);
  return next;
}

export function initSelectionsFromResult(result: AgentIR): {
  selectedToolIndices: Set<number>;
  selectedTriggerIndices: Set<number>;
  selectedConnectorNames: Set<string>;
} {
  return {
    selectedToolIndices: new Set(result.suggested_tools.map((_, i) => i)),
    selectedTriggerIndices: new Set(result.suggested_triggers.map((_, i) => i)),
    selectedConnectorNames: new Set((result.suggested_connectors ?? []).map((c) => c.name)),
  };
}

/** What the user unticked, named so the build can tell it apart from the raw workflow preview. */
export interface ExcludedByUser {
  tools: string[];
  triggers: string[];
  connectors: string[];
}

/** The handoff parse: the AgentIR plus, when anything was unticked, what was. */
export type SelectedImportResult = AgentIR & { excluded_by_user?: ExcludedByUser };

/**
 * The parse narrowed to what the user left ticked on the analyze step. The
 * checkboxes, the "N selected for import" summary and the ledger's
 * "deselected" line all promise that an unticked tool, trigger or connector
 * stays behind; the handoff to the build must carry only the confirmed subset.
 *
 * Narrowing the three arrays is not enough on its own: a surviving connector's
 * `related_triggers` are positional indexes into the UNFILTERED trigger array
 * (so they are remapped), its `related_tools` may name an unticked tool, and
 * `toolGuidance` lists every action node's label. The build also sees the raw
 * workflow JSON, which still shows every node, so the unticked items are named
 * in `excluded_by_user` (the parse is pasted into the build prompt as JSON).
 * With everything ticked the result is the parse unchanged.
 */
export function applySelectionsToResult(
  result: AgentIR,
  selection: Pick<SessionState, 'selectedToolIndices' | 'selectedTriggerIndices' | 'selectedConnectorNames'>,
): SelectedImportResult {
  const keepTool = (i: number) => selection.selectedToolIndices.has(i);
  const keepTrigger = (i: number) => selection.selectedTriggerIndices.has(i);
  const connectors = result.suggested_connectors ?? [];
  const excluded: ExcludedByUser = {
    tools: result.suggested_tools.filter((_, i) => !keepTool(i)),
    triggers: result.suggested_triggers.filter((_, i) => !keepTrigger(i)).map((tr) => tr.description),
    connectors: connectors.filter((c) => !selection.selectedConnectorNames.has(c.name)).map((c) => c.name),
  };
  const nothingExcluded =
    excluded.tools.length === 0 && excluded.triggers.length === 0 && excluded.connectors.length === 0;
  if (nothingExcluded) return { ...result };

  const keptTools = result.suggested_tools.filter((_, i) => keepTool(i));
  const keptToolNames = new Set(keptTools);
  // Old trigger index -> its index in the filtered array.
  const triggerIndex = new Map<number, number>();
  result.suggested_triggers.forEach((_, i) => {
    if (keepTrigger(i)) triggerIndex.set(i, triggerIndex.size);
  });

  return {
    ...result,
    // A parse restored from elsewhere may carry no structured prompt; do not invent one.
    ...(result.structured_prompt
      ? {
        structured_prompt: {
          ...result.structured_prompt,
          toolGuidance: narrowToolGuidance(result, keepTool, keptTools),
        },
      }
      : {}),
    suggested_tools: keptTools,
    suggested_triggers: result.suggested_triggers.filter((_, i) => keepTrigger(i)),
    ...(result.suggested_connectors
      ? {
        suggested_connectors: result.suggested_connectors
          .filter((c) => selection.selectedConnectorNames.has(c.name))
          .map((c) => ({
            ...c,
            ...(c.related_tools
              ? { related_tools: c.related_tools.filter((name) => keptToolNames.has(name)) }
              : {}),
            ...(c.related_triggers
              ? {
                related_triggers: c.related_triggers
                  .filter((i) => triggerIndex.has(i))
                  .map((i) => triggerIndex.get(i)!),
              }
              : {}),
          })),
      }
      : {}),
    excluded_by_user: excluded,
  };
}

/**
 * `toolGuidance` without the unticked tools. When the line is the parser's
 * own (labels recoverable per tool) the kept labels are re-listed; otherwise
 * the kept tool names are, so an unticked label never survives either way.
 */
function narrowToolGuidance(result: AgentIR, keepTool: (i: number) => boolean, keptTools: string[]): string {
  const guidance = result.structured_prompt.toolGuidance ?? '';
  const labels = toolGuidanceLabels(guidance, result.suggested_tools);
  return buildToolGuidance(labels ? labels.filter((_, i) => keepTool(i)) : keptTools);
}

// -- Reducer --

export function sessionReducer(
  slice: SessionState,
  action: N8nImportAction,
  fullState: N8nImportState,
): SessionState {
  switch (action.type) {
    case 'FILE_PARSED': {
      const selections = initSelectionsFromResult(action.parsedResult);
      return {
        ...INITIAL_SESSION,
        workflowName: action.workflowName,
        rawWorkflowJson: action.rawWorkflowJson,
        parsedResult: action.parsedResult,
        platform: action.platform ?? 'n8n',
        platformNeedsConfirmation: action.needsConfirmation ?? false,
        detectedConfidence: action.detectedConfidence ?? 'high',
        ...selections,
      };
    }

    case 'CONFIRM_PLATFORM':
      return { ...slice, platformNeedsConfirmation: false };

    case 'TOGGLE_TOOL':
      return { ...slice, selectedToolIndices: toggleInSet(slice.selectedToolIndices, action.index) };

    case 'TOGGLE_TRIGGER':
      return { ...slice, selectedTriggerIndices: toggleInSet(slice.selectedTriggerIndices, action.index) };

    case 'TOGGLE_CONNECTOR':
      return { ...slice, selectedConnectorNames: toggleInSet(slice.selectedConnectorNames, action.name) };

    case 'CONFIRM_STARTED':
      return { ...slice, confirming: true, error: null };

    case 'CONFIRM_COMPLETED':
      return { ...slice, confirming: false, created: true };

    case 'CONFIRM_FAILED':
      return { ...slice, confirming: false, error: action.error };

    case 'SET_ERROR':
      return { ...slice, error: action.error };

    case 'CLEAR_ERROR':
      return { ...slice, error: null };

    case 'CLEAR_SESSION_WARNING':
      return { ...slice, sessionWarning: null };

    case 'SESSION_CREATED':
      return { ...slice, sessionId: action.sessionId };

    case 'RESTORE_CONTEXT': {
      const selections = action.parsedResult ? initSelectionsFromResult(action.parsedResult) : {};
      return {
        ...slice,
        workflowName: action.workflowName,
        rawWorkflowJson: action.rawWorkflowJson,
        parsedResult: action.parsedResult,
        ...selections,
      };
    }

    case 'GO_TO_STEP': {
      const preconditionError = checkStepPrecondition(action.step, fullState);
      if (preconditionError) return { ...slice, error: preconditionError };
      return { ...slice, error: null };
    }

    case 'QUESTIONS_FAILED':
      return { ...slice, error: action.error || null };

    case 'TRANSFORM_STARTED':
      return { ...slice, error: null };

    case 'TRANSFORM_FAILED':
      return { ...slice, error: action.error };

    case 'TRANSFORM_COMPLETED': {
      if (!normalizeDraftFromUnknown(action.draft) || !action.draft.system_prompt?.trim()) {
        return { ...slice, error: 'Transform output was invalid. Please retry or refine your request.' };
      }
      return slice;
    }

    case 'TRANSFORM_CANCELLED':
      return { ...slice, error: null };

    default:
      return slice;
  }
}
