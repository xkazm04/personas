// @vitest-environment node
// Lives under __tests__/, which tsc skips (node:fs).
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, it, expect } from 'vitest';
import type { ByomPolicy } from '@/api/system/byom';
import {
  validateByomPolicy as validate,
  ENGINE_LABELS,
  PROVIDER_OPTIONS,
  ROUTING_PROVIDER_OPTIONS,
  type PolicyWarningDescriber,
} from '../byomHelpers';

const describe_: PolicyWarningDescriber = (code, params) => `${code}:${Object.values(params).join('|')}`;
const validateByomPolicy = (p: ByomPolicy) => validate(p, describe_);

function policy(over: Partial<ByomPolicy>): ByomPolicy {
  return {
    enabled: true,
    allowed_providers: [],
    blocked_providers: [],
    routing_rules: [],
    compliance_rules: [],
    ...over,
  } as ByomPolicy;
}

// The runner checks a Qwen run against the policy lists, so the lists must be
// able to name it, with exactly the ids the backend's policy engine knows.
describe('BYOM remote-HTTP provider vocabulary', () => {
  it('names exactly the remote provider ids the Rust policy engine knows', () => {
    const raw = readFileSync(resolve(process.cwd(), 'src-tauri/db/src/byom.rs'), 'utf8');
    const decl = raw.match(/pub const REMOTE_HTTP_PROVIDERS: &\[&str\] = &\[([^\]]*)\];/);
    expect(decl, 'REMOTE_HTTP_PROVIDERS declaration not found in byom.rs').not.toBeNull();
    const rustIds = [...(decl?.[1] ?? '').matchAll(/"([^"]+)"/g)].map((m) => m[1]).sort();
    expect(rustIds.length).toBeGreaterThan(0);
    const tsRemoteIds = PROVIDER_OPTIONS.map((p) => p.id)
      .filter((id) => !ROUTING_PROVIDER_OPTIONS.some((r) => r.id === id))
      .sort();
    expect(tsRemoteIds).toEqual(rustIds);
  });

  it('lets the policy lists name qwen without an unknown-provider finding', () => {
    expect(validateByomPolicy(policy({ blocked_providers: ['qwen'] }))).toHaveLength(0);
    expect(validateByomPolicy(policy({ allowed_providers: ['claude_code', 'qwen'] }))).toHaveLength(0);
    const rule = { name: 'EU', workflow_tags: [], allowed_providers: ['qwen'], enabled: true };
    expect(validateByomPolicy(policy({ compliance_rules: [rule] }))).toHaveLength(0);
  });

  it('flags a compliance rule allowing a blocked qwen, like any blocked provider', () => {
    const rule = { name: 'EU', workflow_tags: [], allowed_providers: ['qwen'], enabled: true };
    const w = validateByomPolicy(policy({ blocked_providers: ['qwen'], compliance_rules: [rule] }));
    expect(w).toHaveLength(1);
    expect(w[0]).toMatchObject({ severity: 'error', code: 'compliance_allows_blocked', provider: 'qwen' });
  });

  it('treats a routing rule to qwen as unroutable, since routing selects CLI engines only', () => {
    const rule = { name: 'cheap', task_complexity: 'simple', provider: 'qwen', model: null, enabled: true };
    const w = validateByomPolicy(policy({ routing_rules: [rule] } as Partial<ByomPolicy>));
    expect(w).toHaveLength(1);
    expect(w[0]).toMatchObject({ severity: 'info', code: 'routing_unknown_provider' });
  });

  it('labels a qwen audit row and offers qwen to the lists but not to routing', () => {
    expect(ENGINE_LABELS.qwen).toBe('Qwen Cloud');
    expect(PROVIDER_OPTIONS.map((p) => p.id)).toEqual(['claude_code', 'qwen']);
    expect(ROUTING_PROVIDER_OPTIONS.map((p) => p.id)).toEqual(['claude_code']);
  });
});
