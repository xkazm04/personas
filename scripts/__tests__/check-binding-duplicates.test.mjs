// Self-test for scripts/check-binding-duplicates.mjs.
//
// The negative control is the point: a planted hand-written twin of a binding
// MUST fail the run, a stale allowlist entry MUST fail the run, and an empty
// walk MUST fail the run rather than report a clean tree. Every case runs over
// a throwaway fixture tree, so nothing here moves when the repo's own count does.
//
// Run:  node scripts/__tests__/check-binding-duplicates.test.mjs

import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  checkBindingDuplicates,
  findDuplicatesInText,
  isFailure,
} from "../check-binding-duplicates.mjs";

let passed = 0,
  failed = 0;
function expect(label, cond, detail) {
  if (cond) {
    passed++;
    console.log(`  ok ${label}`);
  } else {
    failed++;
    console.log(`  FAIL ${label}${detail ? ` - ${detail}` : ""}`);
  }
}

const roots = [];
function fixture(files) {
  const root = mkdtempSync(join(tmpdir(), "binddup-"));
  for (const [rel, body] of Object.entries(files)) {
    const full = join(root, rel);
    mkdirSync(join(full, ".."), { recursive: true });
    writeFileSync(full, body, "utf-8");
  }
  roots.push(root);
  return root;
}

const BINDINGS = {
  "src/lib/bindings/DriveEntry.ts": "export type DriveEntry = { name: string, size: bigint };\n",
  "src/lib/bindings/PeerIdentity.ts": "export type PeerIdentity = { peer_id: string };\n",
  "src/lib/bindings/index.ts": "export type { DriveEntry } from './DriveEntry';\n",
};
// Floors off for fixtures; the floor itself has its own case below.
const NO_FLOOR = { minBindingFiles: 0, minSourceFiles: 0 };
const run = (root, allowlist = []) => checkBindingDuplicates({ root, allowlist, ...NO_FLOOR });

// ──────────────────────────────────────────────────────────────────────────
console.log("Case 1: a planted hand-written twin FAILS the run");
{
  const root = fixture({
    ...BINDINGS,
    "src/api/drive.ts": "export interface DriveEntry {\n  name: string;\n  size: number;\n}\n",
  });
  const r = run(root);
  expect("the twin is found", r.duplicates.length === 1 && r.duplicates[0].key === "src/api/drive.ts:DriveEntry",
    JSON.stringify(r.duplicates));
  expect("it is reported as unlisted", r.unlisted.length === 1);
  expect("the run fails", isFailure(r));
  expect("the line is right", r.duplicates[0]?.line === 1, String(r.duplicates[0]?.line));
}

// ──────────────────────────────────────────────────────────────────────────
console.log("\nCase 2: the same twin, allowlisted, passes");
{
  const root = fixture({
    ...BINDINGS,
    "src/api/drive.ts": "export interface DriveEntry { name: string }\n",
  });
  const r = run(root, ["src/api/drive.ts:DriveEntry"]);
  expect("allowlisted twin passes", !isFailure(r), JSON.stringify(r.unlisted));
}

// ──────────────────────────────────────────────────────────────────────────
console.log("\nCase 3: an allowlisted entry that stopped being a duplicate FAILS (list only shrinks)");
{
  const root = fixture({
    ...BINDINGS,
    "src/api/drive.ts": "export type { DriveEntry } from '@/lib/bindings/DriveEntry';\n",
  });
  const r = run(root, ["src/api/drive.ts:DriveEntry"]);
  expect("stale entry reported", r.stale.length === 1 && r.stale[0] === "src/api/drive.ts:DriveEntry", JSON.stringify(r.stale));
  expect("the run fails", isFailure(r));
}

// ──────────────────────────────────────────────────────────────────────────
console.log("\nCase 4: a twin in a SECOND file is new even when the name is allowlisted elsewhere");
{
  const root = fixture({
    ...BINDINGS,
    "src/api/drive.ts": "export interface DriveEntry { name: string }\n",
    "src/features/drive/model.ts": "export type DriveEntry = { name: string };\n",
  });
  const r = run(root, ["src/api/drive.ts:DriveEntry"]);
  expect("second file is unlisted", r.unlisted.length === 1 && r.unlisted[0].file === "src/features/drive/model.ts",
    JSON.stringify(r.unlisted));
}

// ──────────────────────────────────────────────────────────────────────────
console.log("\nCase 5: re-exports and pure aliases of the binding are NOT duplicates");
{
  const names = new Set(["DriveEntry", "PeerIdentity"]);
  const clean = [
    "export type { DriveEntry } from '@/lib/bindings/DriveEntry';",
    "export type DriveEntry = import('@/lib/bindings/DriveEntry').DriveEntry;",
    "import type { DriveEntry as Wire } from '@/lib/bindings/DriveEntry';\nexport type DriveEntry = Wire;",
    "import type { PeerIdentity as P } from '../lib/bindings';\nexport type PeerIdentity =\n  P;",
    "// export interface DriveEntry { name: string }",
    " * export interface DriveEntry {}",
    "export interface DriveEntryRow { name: string }",
  ];
  for (const text of clean) {
    const found = findDuplicatesInText(text, names);
    expect(`clean: ${JSON.stringify(text.split("\n").pop())}`, found.length === 0, JSON.stringify(found));
  }
  const dirty = [
    "export interface DriveEntry extends Base { badge?: string }",
    "export type DriveEntry = Omit<Wire, 'size'> & { size: number };",
    "  export declare interface DriveEntry {}",
    "import type { DriveEntry as Wire } from '@/api/other';\nexport type DriveEntry = Wire;",
    "export type DriveEntry = import('@/api/other').DriveEntry;",
  ];
  for (const text of dirty) {
    const found = findDuplicatesInText(text, names);
    expect(`dirty: ${JSON.stringify(text.split("\n").pop())}`, found.length === 1, JSON.stringify(found));
  }
}

// ──────────────────────────────────────────────────────────────────────────
console.log("\nCase 6: the bindings tree itself, tests and mocks are not walked");
{
  const root = fixture({
    ...BINDINGS,
    "src/api/__tests__/drive.test.ts": "export interface DriveEntry { name: string }\n",
    "src/api/drive.spec.ts": "export interface DriveEntry { name: string }\n",
    "src/api/__mocks__/drive.ts": "export interface DriveEntry { name: string }\n",
  });
  const r = run(root);
  expect("bindings + tests ignored", r.duplicates.length === 0, JSON.stringify(r.duplicates));
  expect("index.ts is not a binding name", !r.duplicates.some((d) => d.name === "index"));
}

// ──────────────────────────────────────────────────────────────────────────
console.log("\nCase 7: FAIL-LOUD - looked at nothing is not found nothing");
{
  const noBindings = fixture({
    "src/lib/bindings/.keep": "",
    "src/api/drive.ts": "export interface DriveEntry { name: string }\n",
  });
  const r1 = checkBindingDuplicates({ root: noBindings, allowlist: [] });
  expect("zero bindings fails even though zero duplicates were found", r1.duplicates.length === 0 && isFailure(r1) && r1.belowFloor);

  const tiny = fixture({ ...BINDINGS, "src/api/a.ts": "export const a = 1;\n" });
  const r2 = checkBindingDuplicates({ root: tiny, allowlist: [], minBindingFiles: 1, minSourceFiles: 50 });
  expect("a walk under the source floor fails", isFailure(r2) && r2.belowFloor);
}

// ──────────────────────────────────────────────────────────────────────────
console.log("\nCase 8: the real repo passes against its own allowlist");
{
  const r = checkBindingDuplicates();
  expect("repo is green", !isFailure(r),
    `unlisted=${r.unlisted.map((d) => d.key).join(",")} stale=${r.stale.join(",")} belowFloor=${r.belowFloor}`);
  expect("repo walk is above both floors", r.bindingCount >= r.bindingFloor && r.sourceFileCount >= r.sourceFloor);
}

for (const root of roots) rmSync(root, { recursive: true, force: true });
console.log(`\n${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
