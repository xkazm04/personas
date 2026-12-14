/**
 * `applySelectionsToResult` - the analyze step's handoff of what the user left
 * ticked. Narrowing the three arrays was not enough: a surviving connector's
 * `related_triggers` pointed into the unfiltered trigger array, and the tool
 * guidance still listed every action node, unticked ones included.
 */
import { describe, it, expect } from 'vitest';
import { runExtractionPipeline, type AdapterResult } from '@/lib/personas/parsers/workflowPipeline';
import { applySelectionsToResult, initSelectionsFromResult } from '../sessionReducer';

function parse() {
  const adapter: AdapterResult = {
    platformLabel: 'n8n',
    platformNoun: 'workflow',
    elementNoun: 'nodes',
    workflowName: 'Mailer',
    nodes: [
      { label: 'Every hour', service: 'schedule', isTrigger: true, rawType: 'n8n-nodes-base.scheduleTrigger' },
      { label: 'New mail', service: 'gmail', isTrigger: true, rawType: 'n8n-nodes-base.gmailTrigger' },
      { label: 'Send mail', service: 'gmail', isTrigger: false, rawType: 'n8n-nodes-base.gmail' },
      { label: 'Post, then pin', service: 'slack', isTrigger: false, rawType: 'n8n-nodes-base.slack' },
      { label: 'Archive', service: 'gmail', isTrigger: false, rawType: 'n8n-nodes-base.gmail' },
    ],
  };
  return runExtractionPipeline(adapter);
}

describe('applySelectionsToResult', () => {
  it('remaps connector related_triggers to the filtered trigger array', () => {
    const result = parse();
    expect(result.suggested_triggers).toHaveLength(2);
    const sel = initSelectionsFromResult(result);
    sel.selectedTriggerIndices = new Set([1]); // untick trigger 0 (schedule)

    const sent = applySelectionsToResult(result, sel);
    expect(sent.suggested_triggers.map((t) => t.description)).toEqual(['New mail (from n8n)']);
    const gmail = sent.suggested_connectors!.find((c) => c.name === 'gmail')!;
    expect(gmail.related_triggers).toEqual([0]);
    for (const c of sent.suggested_connectors!) {
      for (const i of c.related_triggers) expect(sent.suggested_triggers[i]).toBeDefined();
    }
    expect(sent.suggested_connectors!.find((c) => c.name === 'schedule')!.related_triggers).toEqual([]);
  });

  it('drops unticked tools from related_tools and from the tool guidance', () => {
    const result = parse();
    expect(result.structured_prompt.toolGuidance).toContain('Post, then pin');
    const sel = initSelectionsFromResult(result);
    sel.selectedToolIndices = new Set([0, 2]); // untick "Post, then pin"

    const sent = applySelectionsToResult(result, sel);
    expect(sent.structured_prompt.toolGuidance).toBe('Use the following tools in sequence: Send mail, Archive.');
    expect(sent.structured_prompt.toolGuidance).not.toContain('Post');
    expect(sent.suggested_connectors!.find((c) => c.name === 'slack')!.related_tools).toEqual([]);
  });

  it('names the excluded items in the handoff', () => {
    const result = parse();
    const sel = initSelectionsFromResult(result);
    sel.selectedToolIndices = new Set([0, 1]);
    sel.selectedTriggerIndices = new Set([1]);
    sel.selectedConnectorNames = new Set(['gmail', 'slack']);

    const sent = applySelectionsToResult(result, sel);
    expect(sent.excluded_by_user).toEqual({
      tools: [result.suggested_tools[2]],
      triggers: ['Every hour (from n8n)'],
      connectors: ['schedule'],
    });
    expect(JSON.parse(JSON.stringify(sent)).excluded_by_user.connectors).toEqual(['schedule']);
  });

  it('is byte-identical to the parse when everything stays ticked', () => {
    const result = parse();
    const sent = applySelectionsToResult(result, initSelectionsFromResult(result));
    expect(JSON.stringify(sent)).toBe(JSON.stringify(result));
    expect(sent).not.toHaveProperty('excluded_by_user');
  });

  it('falls back to tool names when the guidance is not the parser\'s own', () => {
    const result = { ...parse() };
    result.structured_prompt = { ...result.structured_prompt, toolGuidance: 'Use gmail and slack freely.' };
    const sel = initSelectionsFromResult(result);
    sel.selectedToolIndices = new Set([0]);

    const sent = applySelectionsToResult(result, sel);
    expect(sent.structured_prompt.toolGuidance).toBe(`Use the following tools in sequence: ${result.suggested_tools[0]}.`);
  });
});
