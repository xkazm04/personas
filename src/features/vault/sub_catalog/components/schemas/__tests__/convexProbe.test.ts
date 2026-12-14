import { describe, it, expect, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

vi.mock('@/api/agents/mcpTools', () => ({ healthcheckMcpPreview: vi.fn() }));

const { getDatabaseSchema } = await import('../schemaConfigs');

/**
 * Convex needs a URL and a deploy key, and its probe sent an unauthenticated
 * GET to the URL: any 2xx stored `verified` for a mistyped or revoked key,
 * from the schema form and from the builtin connector alike. No cheap
 * admin-authenticated endpoint is documented (the streaming-export ones are
 * Professional-plan only), so both paths now declare Convex unverifiable
 * rather than keep a reachability check that is stored as a verdict.
 */
describe('Convex probe - no reachability check stored as a key verdict', () => {
  // A deep proxy stands in for the translation bundle.
  const fakeT: Record<string, unknown> = new Proxy({}, { get: () => fakeT });

  it('the schema form offers no probe and says so', () => {
    const convex = getDatabaseSchema(fakeT as never).subTypes.find((st) => st.id === 'convex');
    expect(convex).toBeDefined();
    expect(convex!.healthcheck).toBeUndefined();
    expect(convex!.noHealthcheckHint).toBeDefined();
  });

  it('the builtin seed carries no probe either', () => {
    const seed = JSON.parse(
      readFileSync(join(process.cwd(), 'scripts/connectors/builtin/convex.json'), 'utf-8'),
    ) as { healthcheck_config: unknown };
    expect(seed.healthcheck_config).toBeNull();
    const generated = readFileSync(join(process.cwd(), 'src-tauri/db/src/builtin_connectors.rs'), 'utf-8');
    const entry = generated.slice(generated.indexOf('r##"builtin-convex"##'));
    expect(entry.slice(0, entry.indexOf('services:'))).toContain('healthcheck_config: None');
  });
});
