// @vitest-environment node
import { describe, it, expect } from 'vitest';
import { buildCredentialGraph, analyzeBlastRadius, simulateRevocation, toAgentNodeId } from './credentialGraph';
import type { PersonaHealthSignal } from '@/stores/slices/overview/personaHealthSlice';
import type { CredentialMetadata, ConnectorDefinition, Persona, CredentialEvent } from '@/lib/types/types';
import type { CredentialDependent } from '@/lib/bindings/CredentialDependent';

const cred: CredentialMetadata = {
  id: 'cred-1',
  name: 'GitHub PAT',
  service_type: 'github',
  healthcheck_last_success: true,
} as CredentialMetadata;

const persona: Persona = {
  id: 'persona-1',
  name: 'Researcher',
  color: '#3b82f6',
} as Persona;

function dep(linkType: string, viaConnector: string | null = 'github'): CredentialDependent {
  return {
    persona_id: 'persona-1',
    persona_name: 'Researcher',
    link_type: linkType,
    via_connector: viaConnector,
    last_used_at: null,
  };
}

describe('buildCredentialGraph edge dedupe', () => {
  it('collapses multiple link_types per (cred, persona) into one edge', () => {
    const dependentsMap = new Map<string, CredentialDependent[]>([
      ['cred-1', [dep('event_trigger', null), dep('tool_connector')]],
    ]);
    const graph = buildCredentialGraph([cred], [], [persona], [], dependentsMap);

    const credToAgentEdges = graph.edges.filter(
      (e) => e.source === 'cred-1' && e.target === toAgentNodeId('persona-1'),
    );
    expect(credToAgentEdges).toHaveLength(1);
    // tool_connector outranks event_trigger → solid style wins
    expect(credToAgentEdges[0]?.style).toBe('solid');
  });

  it('keeps the dominant link_type regardless of insertion order', () => {
    // Reverse the insertion order
    const dependentsMap = new Map<string, CredentialDependent[]>([
      ['cred-1', [dep('tool_connector'), dep('event_trigger', null)]],
    ]);
    const graph = buildCredentialGraph([cred], [], [persona], [], dependentsMap);

    const credToAgentEdges = graph.edges.filter(
      (e) => e.source === 'cred-1' && e.target === toAgentNodeId('persona-1'),
    );
    expect(credToAgentEdges).toHaveLength(1);
    expect(credToAgentEdges[0]?.style).toBe('solid');
  });

  it('analyzeBlastRadius counts each agent exactly once with stable via', () => {
    const dependentsMap = new Map<string, CredentialDependent[]>([
      ['cred-1', [dep('audit_log', null), dep('tool_connector')]],
    ]);
    const graph = buildCredentialGraph([cred], [], [persona], [], dependentsMap);
    const blast = analyzeBlastRadius('cred-1', graph);
    expect(blast).not.toBeNull();
    expect(blast!.affectedAgents).toHaveLength(1);
    // The 'via' label comes from via_connector first, falling back to the
    // dominant link_type. Since via_connector is set on the tool_connector
    // dep, it wins deterministically.
    expect(blast!.affectedAgents[0]?.via).toBe('github');
  });

  it('falls back to label = link_type when via_connector is null', () => {
    const dependentsMap = new Map<string, CredentialDependent[]>([
      ['cred-1', [dep('event_trigger', null)]],
    ]);
    const graph = buildCredentialGraph([cred], [], [persona], [], dependentsMap);
    const edge = graph.edges.find((e) => e.source === 'cred-1');
    expect(edge?.label).toBe('event_trigger');
  });

  it('treats unknown link_types as lowest precedence', () => {
    const dependentsMap = new Map<string, CredentialDependent[]>([
      ['cred-1', [dep('audit_log', null), dep('mystery_link', null)]],
    ]);
    const graph = buildCredentialGraph([cred], [], [persona], [], dependentsMap);
    const edge = graph.edges.find((e) => e.source === 'cred-1');
    // audit_log is known and outranks the unknown 'mystery_link'
    expect(edge?.label).toBe('audit_log');
  });
});

describe('simulateRevocation persona grade', () => {
  function signal(source: PersonaHealthSignal['successRateSource']): PersonaHealthSignal {
    return {
      personaId: 'persona-1',
      grade: 'healthy',
      successRateSource: source,
      recentExecutions: 14,
      dailyBurnRate: 0.5,
    } as PersonaHealthSignal;
  }
  const graph = buildCredentialGraph(
    [cred],
    [],
    [persona],
    [],
    new Map<string, CredentialDependent[]>([['cred-1', [dep('tool_connector')]]]),
  );

  it.each(['unknown', 'proxy'] as const)(
    'does not report a %s success rate as a healthy persona',
    (source) => {
      const sim = simulateRevocation('cred-1', graph, [signal(source)], [cred]);
      expect(sim?.affectedPersonas[0]?.grade).toBe('unknown');
    },
  );

  it('keeps the grade of a persona whose success rate was measured', () => {
    const sim = simulateRevocation('cred-1', graph, [signal('measured')], [cred]);
    expect(sim?.affectedPersonas[0]?.grade).toBe('healthy');
  });
});

describe('graph health reads the typed state, not the raw boolean', () => {
  // The backend stores healthcheck_last_success: true for a connector with no
  // live probe; only the persisted typed token tells the two apart.
  function withState(id: string, state: string | null, success: boolean | null): CredentialMetadata {
    return {
      id,
      name: id,
      service_type: 'github',
      healthcheck_last_success: success,
      metadata: state ? JSON.stringify({ healthcheck_last_state: state }) : null,
    } as CredentialMetadata;
  }

  it.each(['unverifiable', 'unreachable'] as const)(
    'a %s credential is neither healthy nor broken, on the node and as a failover',
    (state) => {
      const alt = withState('cred-2', state, true);
      const all = [cred, alt];
      const graph = buildCredentialGraph(all, [], [persona], [], new Map());

      const node = graph.nodes.find((n) => n.id === 'cred-2');
      expect(node?.meta.healthOk).toBeNull();

      const sim = simulateRevocation('cred-1', graph, [], all);
      expect(sim?.failoverSuggestions).toHaveLength(1);
      expect(sim?.failoverSuggestions[0]?.healthOk).toBeNull();
      // The "fail over to a healthy credential" mitigation keys on healthOk === true.
      expect(sim?.failoverSuggestions.some((f) => f.healthOk === true)).toBe(false);
    },
  );

  it('verified and failed credentials keep their verdict', () => {
    const ok = withState('cred-ok', 'verified', true);
    const bad = withState('cred-bad', 'failed', false);
    const legacyOk = withState('cred-legacy', null, true);
    const untested = withState('cred-untested', null, null);
    const graph = buildCredentialGraph([ok, bad, legacyOk, untested], [], [], [], new Map());
    const meta = (id: string) => graph.nodes.find((n) => n.id === id)?.meta.healthOk;
    expect(meta('cred-ok')).toBe(true);
    expect(meta('cred-bad')).toBe(false);
    expect(meta('cred-legacy')).toBe(true);
    expect(meta('cred-untested')).toBeNull();
  });
});

const _connectorsUnused: ConnectorDefinition[] = [];
const _eventsUnused: CredentialEvent[] = [];
void _connectorsUnused;
void _eventsUnused;
