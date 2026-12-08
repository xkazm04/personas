/**
 * The scan report's notes carry three things the ledger must tell apart: a
 * failed scan's reason, a failed RESCAN's reason with the previous scan's notes
 * kept after it, and the no-CLI probe marker. The scan command writes them;
 * this test reads its constants at run time so the parser cannot drift.
 */
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

import {
  parseScanNotes,
  PROBE_ONLY_NOTE,
  RESCAN_FAILED_PREFIX,
  RESCAN_KEPT_SEPARATOR,
} from '../ScanReportPanel';

const SITES_RS = readFileSync(resolve(process.cwd(), 'src-tauri/src/commands/browser/sites.rs'), 'utf8');

function rustStr(name: string): string {
  const m = SITES_RS.match(new RegExp(`const ${name}: &str = "([^"]*)";`));
  if (!m) throw new Error(`${name} not found in sites.rs`);
  return m[1]!;
}

describe('scan notes parity with the scan command', () => {
  it('reads the same rescan prefixes the Rust scan command writes', () => {
    expect(RESCAN_FAILED_PREFIX).toBe(rustStr('RESCAN_FAILED_PREFIX'));
    expect(RESCAN_KEPT_SEPARATOR).toBe(rustStr('RESCAN_KEPT_SEPARATOR'));
  });

  it('recognises the probe-only note the no-CLI fallback writes', () => {
    const m = SITES_RS.match(/fn probe_only_scan[\s\S]*?notes: "([^"]*)"/);
    expect(m, 'probe_only_scan notes literal').toBeTruthy();
    expect(m![1]!.startsWith(PROBE_ONLY_NOTE)).toBe(true);
  });
});

describe('parseScanNotes', () => {
  it('a failed first scan: the whole note is the reason, nothing else', () => {
    expect(parseScanNotes('failed', 'the scan did not finish within 600s')).toEqual({
      failure: 'the scan did not finish within 600s', notes: '', probeOnly: false, keptPrevious: false,
    });
  });

  it('a failed rescan that kept a probe report: reason, kept notes, still a probe', () => {
    const raw = `${RESCAN_FAILED_PREFIX}the local bridge server is not up${RESCAN_KEPT_SEPARATOR}probe-only: no CLI`;
    expect(parseScanNotes('failed', raw)).toEqual({
      failure: 'the local bridge server is not up', notes: 'probe-only: no CLI', probeOnly: true, keptPrevious: true,
    });
  });

  it('a failed rescan whose previous scan had no notes', () => {
    expect(parseScanNotes('failed', `${RESCAN_FAILED_PREFIX}timeout`)).toEqual({
      failure: 'timeout', notes: '', probeOnly: false, keptPrevious: true,
    });
  });

  it('a proposed probe is labelled a probe; a model scan is not', () => {
    expect(parseScanNotes('proposed', 'probe-only: no CLI').probeOnly).toBe(true);
    expect(parseScanNotes('proposed', 'ok').probeOnly).toBe(false);
    expect(parseScanNotes('proposed', 'ok').failure).toBeNull();
  });
});
