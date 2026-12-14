/**
 * Template content hashing and the built-in template registry.
 *
 * `computeContentHashSync` is the digest the load-time checksum gate in
 * `templateCatalog.ts` compares against the generated checksum manifest
 * (`scripts/generate-template-checksums.mjs` carries the same function).
 *
 * The frontend trust layer that once sat on top of this module (origin
 * detection, a Verified/Sandboxed/Untrusted verdict, a sandbox policy and its
 * enforcement helpers) was retired on 2026-12-08: it rendered nowhere and no
 * live code path read its verdict. The two registries below are still filled
 * by the catalog loader and the seeder, but nothing reads them today.
 */

// -- Content hashing --------------------------------------------------

/**
 * Synchronous content hash using a simple deterministic hash.
 * Used when Web Crypto is unavailable or sync computation is needed.
 */
export function computeContentHashSync(content: string): string {
  let h1 = 0xdeadbeef;
  let h2 = 0x41c6ce57;
  for (let i = 0; i < content.length; i++) {
    const ch = content.charCodeAt(i);
    h1 = Math.imul(h1 ^ ch, 2654435761);
    h2 = Math.imul(h2 ^ ch, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507);
  h1 ^= Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507);
  h2 ^= Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return (4294967296 * (2097151 & h2) + (h1 >>> 0)).toString(16).padStart(16, '0');
}

// -- Known built-in templates -----------------------------------------

/** Set of template IDs that ship with the application (filled at catalog load). */
const builtinTemplateIds = new Set<string>();

/** Digest of each built-in's `design_result`, recorded by the seeder as it writes the row. */
const builtinTemplateHashes = new Map<string, string>();

/** Register all built-in template IDs from the catalog. */
export function registerBuiltinTemplates(ids: string[]): void {
  for (const id of ids) {
    builtinTemplateIds.add(id);
  }
}

/** Record the `design_result` digest the seeder wrote for a built-in id. */
export function registerBuiltinContentHash(id: string, contentHash: string): void {
  builtinTemplateHashes.set(id, contentHash);
}
