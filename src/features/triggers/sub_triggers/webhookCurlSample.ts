/**
 * The one builder for every "sample curl" a webhook trigger offers.
 *
 * The receiver makes HMAC mandatory (`engine/webhook.rs`, `handle_webhook`): a
 * request without `x-hub-signature-256` / `x-signature-256` /
 * `x-webhook-signature` carrying `sha256=<hex>` over the raw body is answered
 * 401. So a sample that a user can paste and see succeed has to compute that
 * signature, and the only input it needs is the secret.
 *
 * The secret is a shell variable, `SECRET`, so the creation-time sample and the
 * drawer's later sample are the same script: the creation sheet fills in the
 * plaintext it still holds; the drawer cannot (the secret is encrypted at rest
 * and the drawer keeps only its last four characters), so it fills in a
 * placeholder and a comment saying where the value comes from. Never pass a
 * secret read back from a stored row into this function.
 */

/** Placeholder the drawer's sample carries instead of a secret it cannot read. */
export const WEBHOOK_SECRET_PLACEHOLDER = '<your webhook secret>';

/** The signed request a sender has to reproduce, as a copy-pasteable script. */
export function buildSignedCurlSample(url: string, secret: string = WEBHOOK_SECRET_PLACEHOLDER): string {
  const isPlaceholder = secret === WEBHOOK_SECRET_PLACEHOLDER;
  return [
    ...(isPlaceholder
      ? ['# Replace the placeholder with the secret shown once when this trigger was created.']
      : []),
    `SECRET='${secret}'`,
    `BODY='{"event":"ping"}'`,
    `SIG=$(printf '%s' "$BODY" | openssl dgst -sha256 -hmac "$SECRET" | sed 's/^.* //')`,
    `curl -X POST ${url} \\`,
    `  -H 'Content-Type: application/json' \\`,
    `  -H "x-hub-signature-256: sha256=$SIG" \\`,
    `  -d "$BODY"`,
  ].join('\n');
}
