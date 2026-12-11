// File the operator answer to one inbox item through the door its source owns.
// WP2. The partner never writes the app DB: an answer that needs the app either goes through a
// door the app itself serves, or comes back ok:false with the exact human fix.

import path from 'node:path';
import { loadConfig } from './contract.mjs';
import { execFileP, postPeer, PERSONAS_ROOT, APPMASTER_CLI } from './dispatch.mjs';
import { argSafe } from './auth.mjs';

export const MASTER_CLI = () => path.join(PERSONAS_ROOT, '.claude', 'skills', 'master', 'master.mjs');
/** The test-automation bridge master.mjs answers reviews through (scripts/test/bridge.mjs). */
export const BRIDGE_BASE = () => process.env.PERSONAS_BASE || 'http://127.0.0.1:17321';
export const OTHER_CHOICE = 'Other';
export const APP_CLOSED_REVIEW = 'the Personas app must be open: answer it in Approvals';

const tail = (r) => (r.stderr || r.stdout || r.error || '').trim().slice(0, 400);

/**
 * (item, answer, deps) => { ok, via, detail }  // appmaster -> AM answer; review -> outbox; session -> local send or peer /answer
 * Never throws: a refusal, an unreachable peer or a broken door is ok:false with the fix. Every
 * call is journaled as an `answer` line. deps: { config, logEvent, answerLocal, localDeps, fetchImpl, timeoutMs }
 */
export async function answerItem(item, { choice, notes = '' } = {}, deps = {}) {
  const config = deps.config ?? loadConfig();
  let result;
  try {
    if (!item || typeof item !== 'object') result = { ok: false, via: 'none', detail: 'no inbox item given' };
    else if (item.deviceId === config.deviceId) {
      result = await (deps.answerLocal ?? answerLocal)(item, { choice, notes }, deps.localDeps ?? {});
    } else {
      const peer = (config.peers ?? []).find((p) => p.deviceId === item.deviceId);
      if (!peer) {
        result = { ok: false, via: 'peer', detail: `no peer configured for device ${item.deviceId}: add it with node scripts/partner/setup.mjs hub --peer <url> --peer-token <token>` };
      } else {
        try {
          // Only the id travels: the collector answers the row of that id in its OWN inbox, so
          // nothing this side says about the item's options or ref can steer the answer.
          result = await postPeer(peer, '/answer', { item: { id: item.id }, choice, notes }, deps);
        } catch (e) {
          const why = e?.message || String(e);
          const down = /unreachable|timed out/.test(why);
          result = { ok: false, via: 'peer', detail: down ? `${why}. On ${peer.name ?? item.deviceId}, start the collector: node scripts/partner/collector.mjs serve` : why };
        }
      }
    }
  } catch (e) {
    result = { ok: false, via: item?.source ?? 'none', detail: e?.message || String(e) };
  }
  result = { ok: !!result?.ok, via: result?.via ?? 'none', detail: result?.detail ?? '', ...result };

  const line = { itemId: item?.id, source: item?.source, choice, notes, ok: result.ok, via: result.via };
  for (const k of Object.keys(line)) if (line[k] === undefined || line[k] === null) delete line[k];
  try {
    (deps.logEvent ?? (await import('./ledger.mjs')).logEvent)('answer', line);
  } catch (e) {
    result.journalError = e?.message || String(e);
  }
  return result;
}

/**
 * (item, answer, deps) => { ok, via, detail }  // the half that runs on the PC owning the item
 * deps: { exec, fetchImpl, appmasterCli, masterCli, personasRoot, bridgeBase }
 */
export async function answerLocal(item, { choice, notes = '' } = {}, deps = {}) {
  const exec = deps.exec ?? execFileP;
  const ref = item?.ref ?? {};
  const text = String(notes ?? '');
  switch (item?.source) {
    case 'appmaster': {
      const options = (item.options ?? []).map(String);
      const want = String(choice ?? '').trim();
      const label = options.find((o) => o.trim().toLowerCase() === want.toLowerCase());
      const isOther = want.toLowerCase() === OTHER_CHOICE.toLowerCase();
      if (!label && !isOther) {
        return { ok: false, via: 'appmaster', detail: `"${want}" is not an option. Choose one of: ${[...options, OTHER_CHOICE].join(', ')}` };
      }
      if (isOther && !text.trim()) return { ok: false, via: 'appmaster', detail: 'choice Other needs notes: say what you want instead' };
      if (!ref.askId) return { ok: false, via: 'appmaster', detail: 'the item carries no askId: answer it with node .claude/skills/appmaster/appmaster.mjs asks' };
      const args = [deps.appmasterCli ?? APPMASTER_CLI(), 'answer', '--ask', argSafe(ref.askId), '--choice', argSafe(label ?? OTHER_CHOICE), '--notes', argSafe(text)];
      const r = await exec(process.execPath, args, { cwd: deps.personasRoot ?? PERSONAS_ROOT });
      if (r.code === 0) {
        let ask; try { ask = JSON.parse(r.stdout); } catch { ask = undefined; }
        return { ok: true, via: 'appmaster', detail: `answered ask ${ref.askId}: ${label ?? OTHER_CHOICE}`, ...(ask ? { ask } : {}) };
      }
      if (r.code === 2) {
        let refused; try { refused = JSON.parse(r.stdout); } catch { refused = undefined; }
        const why = refused?.refused ?? tail(r);
        const opts = Array.isArray(refused?.options) ? ` Options: ${refused.options.join(', ')}` : '';
        return { ok: false, via: 'appmaster', detail: `the App Master refused: ${why}.${opts}` };
      }
      return { ok: false, via: 'appmaster', detail: `appmaster answer failed (exit ${r.code}): ${tail(r)}` };
    }

    case 'review': {
      const status = { approve: 'approved', approved: 'approved', reject: 'rejected', rejected: 'rejected', resolve: 'resolved', resolved: 'resolved' }[String(choice ?? '').trim().toLowerCase()];
      if (!status) return { ok: false, via: 'review', detail: `a review takes approve, reject or resolve, not "${choice}": answer anything else in Approvals` };
      if (!ref.reviewId) return { ok: false, via: 'review', detail: 'the item carries no reviewId: answer it in Approvals' };
      // master.mjs answers through the running app's test-automation bridge; probe it first so a
      // closed app is a clear refusal instead of a stack trace. The DB is never written here.
      const base = deps.bridgeBase ?? BRIDGE_BASE();
      const up = await probe(`${base}/health`, deps.fetchImpl ?? globalThis.fetch);
      if (!up) return { ok: false, via: 'review', detail: APP_CLOSED_REVIEW, why: `no app bridge at ${base} (a test-automation build serves it)` };
      const args = [deps.masterCli ?? MASTER_CLI(), 'answer', '--review', argSafe(ref.reviewId), '--status', status, '--notes', argSafe(text)];
      const r = await exec(process.execPath, args, { cwd: deps.personasRoot ?? PERSONAS_ROOT, env: { ...process.env, PERSONAS_BASE: base } });
      if (r.code === 0) return { ok: true, via: 'review', detail: (r.stdout.trim() || `review ${ref.reviewId} ${status}`).slice(0, 400) };
      return { ok: false, via: 'review', detail: `${APP_CLOSED_REVIEW} (master.mjs answer failed: ${tail(r)})` };
    }

    case 'session': {
      const msg = [String(choice ?? '').trim(), text.trim()].filter(Boolean).join('. ');
      const permission = !!ref.permission;
      const detail = { action: 'SendMessage', to: ref.name ?? ref.sessionId, text: msg, permission };
      if (ref.sessionId) detail.sessionId = ref.sessionId;
      if (permission) detail.note = 'This session waits on a permission prompt, which cannot be approved by message: tap it in the Claude app.';
      return { ok: false, via: 'session', detail };
    }

    case 'standup': {
      const state = { accept: 'accepted', accepted: 'accepted', skip: 'skipped', skipped: 'skipped', edit: 'edited', edited: 'edited' }[String(choice ?? '').trim().toLowerCase()];
      const patch = { id: ref.itemId ?? ref.index, ...(state ? { state } : { chosen: String(choice ?? '') }) };
      return {
        ok: false, via: 'standup',
        detail: {
          text: "The Personas app must be open: answer it in Athena's Standup.",
          door: 'PATCH /companion/standup/item',
          body: { standupId: ref.standupId, patch },
          auth: 'the app local HTTP token from ~/.personas/local-http.json (local_http auth::guard)',
          needsApp: true,
        },
      };
    }

    default:
      return { ok: false, via: 'none', detail: `unknown inbox source ${item?.source}` };
  }
}

async function probe(url, fetchImpl, timeoutMs = 1500) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), timeoutMs);
  try {
    const r = await fetchImpl(url, { signal: ctrl.signal });
    return r.status === 200;
  } catch {
    return false;
  } finally {
    clearTimeout(timer);
  }
}
