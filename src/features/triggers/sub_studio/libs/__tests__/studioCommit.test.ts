// @vitest-environment node
/**
 * Pins the Chain Studio commit contract: which draft links are committable,
 * through which path (direct chain-trigger vs configure-&-commit modal), and
 * the exact backend shapes the mapping produces — especially the jsonpath
 * condition (engine/chain.rs names the path field literally "jsonpath").
 */
import { describe, it, expect } from 'vitest';
import {
  commitBlocker, draftLinkToTriggerInput, formConfigToTriggerInput,
  linkCommitsViaForm, sameRoute, FORM_COMMITTABLE_SOURCE_TYPES,
} from '../studioCommit';
import type { DraftLink } from '../studioDraftModel';
import type { LiveRoute } from '../routeCodec';
import { TRIGGER_BLOCK_TEMPLATES } from '../triggerStudioConstants';

const personaLink = (over: Partial<DraftLink> = {}): DraftLink => ({
  id: 'l1',
  source: { kind: 'persona', personaId: 'src-1' },
  targetPersonaId: 'tgt-1',
  condition: null,
  ...over,
});

const triggerLink = (triggerType: string): DraftLink => ({
  id: 'l2',
  source: { kind: 'trigger', triggerType },
  targetPersonaId: 'tgt-1',
  condition: null,
});

describe('commitBlocker', () => {
  it('offers only committable signal sources on the Studio rail', () => {
    for (const template of TRIGGER_BLOCK_TEMPLATES) {
      expect(commitBlocker(triggerLink(template.triggerType)), template.triggerType).toBeNull();
    }
    expect(new Set(TRIGGER_BLOCK_TEMPLATES.map((template) => template.triggerType))).toEqual(FORM_COMMITTABLE_SOURCE_TYPES);
  });

  it('persona links with simple conditions are committable', () => {
    expect(commitBlocker(personaLink())).toBeNull();
    expect(commitBlocker(personaLink({ condition: 'on_success' }))).toBeNull();
    expect(commitBlocker(personaLink({ condition: 'on_failure' }))).toBeNull();
  });

  it('output_match blocks until both path and expected are filled', () => {
    expect(commitBlocker(personaLink({ condition: 'output_match' }))).toBe('output_match');
    expect(commitBlocker(personaLink({
      condition: 'output_match', outputMatch: { path: '$.a', expected: '' },
    }))).toBe('output_match');
    expect(commitBlocker(personaLink({
      condition: 'output_match', outputMatch: { path: '  ', expected: 'x' },
    }))).toBe('output_match');
    expect(commitBlocker(personaLink({
      condition: 'output_match', outputMatch: { path: '$.result.status', expected: 'approved' },
    }))).toBeNull();
  });

  it('form-committable signal sources are unblocked; others stay blocked', () => {
    for (const type of FORM_COMMITTABLE_SOURCE_TYPES) {
      expect(commitBlocker(triggerLink(type))).toBeNull();
      expect(linkCommitsViaForm(triggerLink(type))).toBe(true);
    }
    // chain-as-source = use a persona source; manual has nothing to configure.
    expect(commitBlocker(triggerLink('chain'))).toBe('signal_source');
    expect(commitBlocker(triggerLink('manual'))).toBe('signal_source');
    expect(linkCommitsViaForm(triggerLink('chain'))).toBe(false);
  });
});

describe('draftLinkToTriggerInput', () => {
  it('maps simple conditions onto the backend ChainCondition', () => {
    const input = draftLinkToTriggerInput(personaLink({ condition: 'on_success' }));
    expect(input).not.toBeNull();
    expect(input?.persona_id).toBe('tgt-1');
    expect(input?.trigger_type).toBe('chain');
    const cfg = JSON.parse(input!.config);
    expect(cfg.source_persona_id).toBe('src-1');
    expect(cfg.condition).toEqual({ type: 'success' });
    expect(cfg.event_type).toBe('chain_triggered');
    expect(cfg.payload_forward).toBe(true);
  });

  it('maps output_match to the jsonpath condition with the literal field names', () => {
    const input = draftLinkToTriggerInput(personaLink({
      condition: 'output_match',
      outputMatch: { path: ' $.result.status ', expected: ' approved ' },
    }));
    const cfg = JSON.parse(input!.config);
    expect(cfg.condition).toEqual({
      type: 'jsonpath',
      jsonpath: '$.result.status', // trimmed; field literally named "jsonpath"
      expected: 'approved',
    });
  });

  it('returns null for incomplete output_match and for signal sources', () => {
    expect(draftLinkToTriggerInput(personaLink({ condition: 'output_match' }))).toBeNull();
    expect(draftLinkToTriggerInput(triggerLink('schedule'))).toBeNull();
  });
});

describe('formConfigToTriggerInput', () => {
  it('creates the source-typed trigger on the TARGET persona', () => {
    const input = formConfigToTriggerInput(triggerLink('schedule'), 'schedule', {
      cron: '0 3 * * 1', timezone: 'Europe/Prague',
    });
    expect(input.persona_id).toBe('tgt-1');
    expect(input.trigger_type).toBe('schedule');
    expect(input.enabled).toBe(true);
    expect(JSON.parse(input.config)).toEqual({ cron: '0 3 * * 1', timezone: 'Europe/Prague' });
  });
});

describe('commitBlocker duplicate verdict', () => {
  // A live route decoded by routeCodec.triggersToRoutes, shaped like the draft that wrote it.
  const live = (over: Partial<LiveRoute> = {}): LiveRoute => ({
    source: { kind: 'persona', personaId: 'src-1' },
    targetPersonaId: 'tgt-1',
    condition: null,
    primaryTriggerId: 'trg-live',
    triggerIds: ['trg-live'],
    enabled: true,
    eventType: 'chain_triggered',
    useCaseId: null,
    ...over,
  });

  it('blocks a persona link equal to a live route (source, target, condition)', () => {
    expect(commitBlocker(personaLink(), [live()])).toBe('duplicate');
    expect(commitBlocker(personaLink({ condition: 'on_success' }), [live({ condition: 'on_success' })])).toBe('duplicate');
  });

  it('a paused live route still counts: resuming it would run the target twice', () => {
    expect(commitBlocker(personaLink(), [live({ enabled: false })])).toBe('duplicate');
  });

  it('a link differing only in condition stays committable', () => {
    expect(commitBlocker(personaLink({ condition: 'on_failure' }), [live({ condition: 'on_success' })])).toBeNull();
    expect(commitBlocker(personaLink({ condition: null }), [live({ condition: 'on_success' })])).toBeNull();
  });

  it('a different source or target is a different route', () => {
    expect(commitBlocker(personaLink(), [live({ source: { kind: 'persona', personaId: 'src-2' } })])).toBeNull();
    expect(commitBlocker(personaLink(), [live({ targetPersonaId: 'tgt-2' })])).toBeNull();
  });

  it('output_match compares the trimmed path and expected value', () => {
    const om = { path: ' $.status ', expected: 'ok ' };
    const liveOm = live({ condition: 'output_match', outputMatch: { path: '$.status', expected: 'ok' } });
    expect(commitBlocker(personaLink({ condition: 'output_match', outputMatch: om }), [liveOm])).toBe('duplicate');
    expect(commitBlocker(personaLink({
      condition: 'output_match', outputMatch: { path: '$.status', expected: 'failed' },
    }), [liveOm])).toBeNull();
    // An incomplete output_match is reported as incomplete, not as a duplicate.
    expect(commitBlocker(personaLink({ condition: 'output_match' }), [liveOm])).toBe('output_match');
  });

  it('marketplace drafts are checked against a live shared:<slug> listener on the same target', () => {
    const feed: DraftLink = { id: 'm1', source: { kind: 'marketplace', slug: 'ci', label: 'CI' }, targetPersonaId: 'tgt-1', condition: null };
    const liveFeed = live({ source: { kind: 'marketplace', slug: 'ci', label: 'ci' }, eventType: 'shared:ci' });
    expect(commitBlocker(feed, [liveFeed])).toBe('duplicate');
    expect(commitBlocker(feed, [live({ source: { kind: 'marketplace', slug: 'other', label: 'other' } })])).toBeNull();
    expect(commitBlocker({ ...feed, targetPersonaId: 'tgt-2' }, [liveFeed])).toBeNull();
  });

  it('signal sources are never duplicates by shape (two schedules into one persona are distinct routes)', () => {
    expect(commitBlocker(triggerLink('schedule'), [live({ source: { kind: 'trigger', triggerType: 'schedule' } })])).toBeNull();
  });

  it('sameRoute is symmetric over draft and live shapes', () => {
    expect(sameRoute(personaLink(), live())).toBe(true);
    expect(sameRoute(live(), personaLink())).toBe(true);
  });
});
