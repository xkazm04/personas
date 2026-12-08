// @vitest-environment node
import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { REJECT_ACTION_LABELS } from '../rowWrites';

// GATE OVER THE ARTIFACT: a cloud review's chosen branch is classified on the
// client (the cloud worker has no dispatch door), a local one by
// `dispatch_review_action` in src-tauri/src/commands/design/reviews.rs. Both
// read the same "no" word list, so this test reads the Rust list at run time
// instead of trusting a hand-copy (precedent: serverConfigParity.test.ts).
const REVIEWS_RS = resolve(__dirname, '../../../../src-tauri/src/commands/design/reviews.rs');

function rustRejectLabels(): string[] {
  const src = readFileSync(REVIEWS_RS, 'utf8');
  const list = /const REJECT_ACTION_LABELS: &\[&str\] = &\[([^\]]*)\];/.exec(src)?.[1] ?? '';
  return [...list.matchAll(/"([^"]*)"/g)].map((m) => m[1] ?? '');
}

describe('reject action labels: client list <-> Rust list parity', () => {
  it('finds the Rust list it claims to gate', () => {
    // A parse that matched nothing must fail, not report clean.
    expect(rustRejectLabels().length).toBeGreaterThanOrEqual(3);
  });

  it('holds exactly the words Rust holds', () => {
    expect([...REJECT_ACTION_LABELS].sort()).toEqual(rustRejectLabels().sort());
  });
});
