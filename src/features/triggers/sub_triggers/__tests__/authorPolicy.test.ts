/**
 * The webhook author gate's in-app control (scout-06 F2). The engine's
 * `decide_author` (src-tauri/src/engine/webhook.rs) reads `allowed_authors`
 * from the RAW trigger config; these helpers must read it the same way and
 * must never drop it (or any other key) when an unrelated field is edited.
 */
import { describe, expect, it } from 'vitest';
import {
  parseRawConfig,
  parseTriggerConfig,
  readAuthorPolicy,
  withAuthorPolicy,
} from '@/lib/utils/platform/triggerConstants';
import { isReceivedNotRun } from '../WebhookRequestInspector';

describe('readAuthorPolicy mirrors decide_author', () => {
  it('absent or non-list means owner only', () => {
    expect(readAuthorPolicy(undefined)).toEqual({ mode: 'owner' });
    expect(readAuthorPolicy(null)).toEqual({ mode: 'owner' });
    expect(readAuthorPolicy(42)).toEqual({ mode: 'owner' });
  });

  it('"*" anywhere in the list admits anyone', () => {
    expect(readAuthorPolicy(['*'])).toEqual({ mode: 'anyone' });
    expect(readAuthorPolicy('bob, *')).toEqual({ mode: 'anyone' });
  });

  it('an array or comma string is a lowercased login list', () => {
    expect(readAuthorPolicy(['Bob', ' carol '])).toEqual({ mode: 'listed', logins: ['bob', 'carol'] });
    expect(readAuthorPolicy('eve, Frank')).toEqual({ mode: 'listed', logins: ['eve', 'frank'] });
  });

  it('an empty list keeps its engine meaning: nobody, not owner-only', () => {
    expect(readAuthorPolicy([])).toEqual({ mode: 'listed', logins: [] });
  });
});

describe('withAuthorPolicy', () => {
  const raw = { webhook_secret: 's3cret', rate_limit: { max_per_minute: 3 }, allowed_authors: ['bob'] };

  it('owner only removes the key and keeps every other key', () => {
    const next = withAuthorPolicy(raw, { mode: 'owner' });
    expect('allowed_authors' in next).toBe(false);
    expect(next.webhook_secret).toBe('s3cret');
    expect(next.rate_limit).toEqual({ max_per_minute: 3 });
  });

  it('anyone writes ["*"], listed writes the logins', () => {
    expect(withAuthorPolicy(raw, { mode: 'anyone' }).allowed_authors).toEqual(['*']);
    expect(withAuthorPolicy(raw, { mode: 'listed', logins: ['Carol', ' '] }).allowed_authors).toEqual(['carol']);
  });

  it('does not mutate its input', () => {
    withAuthorPolicy(raw, { mode: 'owner' });
    expect(raw.allowed_authors).toEqual(['bob']);
  });
});

describe('an unrelated edit preserves allowed_authors', () => {
  it('the rate-limit / active-hours edit path (raw config round trip) keeps the list', () => {
    const stored = JSON.stringify({ webhook_secret: 's', allowed_authors: ['bob', 'carol'] });
    // TriggerListItem's edits start from the raw config and add one key.
    const edited = { ...parseRawConfig(stored), rate_limit: { max_per_minute: 5 } };
    const reparsed = parseTriggerConfig('webhook', JSON.stringify(edited));
    expect(reparsed.type === 'webhook' && reparsed.author_policy).toEqual({ mode: 'listed', logins: ['bob', 'carol'] });
  });
});

describe('isReceivedNotRun', () => {
  it('a 202 with no event and a reason is "not run", not success', () => {
    expect(isReceivedNotRun({ statusCode: 202, eventId: null, errorMessage: "Author 'eve' is not allowed" })).toBe(true);
  });

  it('an accepted delivery and a 4xx are not "not run"', () => {
    expect(isReceivedNotRun({ statusCode: 200, eventId: 'evt-1', errorMessage: null })).toBe(false);
    expect(isReceivedNotRun({ statusCode: 403, eventId: null, errorMessage: 'Invalid HMAC signature' })).toBe(false);
  });
});
