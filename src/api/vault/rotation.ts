import { invokeWithTimeout as invoke } from "@/lib/tauriInvoke";

import type { RotationPolicy } from "@/lib/bindings/RotationPolicy";
import type { CreateRotationPolicyInput } from "@/lib/bindings/CreateRotationPolicyInput";
import type { UpdateRotationPolicyInput } from "@/lib/bindings/UpdateRotationPolicyInput";
import type { RotationHistoryEntry } from "@/lib/bindings/RotationHistoryEntry";
import type { Remediation } from "@/lib/bindings/Remediation";
import type { AnomalyScore } from "@/lib/bindings/AnomalyScore";
import type { HealthcheckEntry } from "@/lib/bindings/HealthcheckEntry";
import type { RotationStatus } from "@/lib/bindings/RotationStatus";
import type { OAuthTokenMetric } from "@/lib/bindings/OAuthTokenMetric";
import type { OAuthTokenLifetimeSummary } from "@/lib/bindings/OAuthTokenLifetimeSummary";
export type { RotationPolicy, CreateRotationPolicyInput, UpdateRotationPolicyInput, RotationHistoryEntry, Remediation, AnomalyScore, HealthcheckEntry, RotationStatus, OAuthTokenMetric, OAuthTokenLifetimeSummary };

// ============================================================================
// API Functions
// ============================================================================

export const listRotationPolicies = (credentialId: string) =>
  invoke<RotationPolicy[]>("list_rotation_policies", { credentialId });

export const createRotationPolicy = (input: CreateRotationPolicyInput) =>
  invoke<RotationPolicy>("create_rotation_policy", { input });

/** Partial: an omitted field is left as stored (the backend reads a missing
 *  field as None). Send only what the person changed, never null placeholders. */
export const updateRotationPolicy = (id: string, input: Partial<UpdateRotationPolicyInput>) =>
  invoke<RotationPolicy>("update_rotation_policy", { id, input });

export const deleteRotationPolicy = (id: string) =>
  invoke<string>("delete_rotation_policy", { id });

export const getRotationHistory = (credentialId: string, limit?: number) =>
  invoke<RotationHistoryEntry[]>("get_rotation_history", { credentialId, limit: limit });

/** Batched: rotation history for many credentials in one IPC round-trip, keyed
 *  by credential id. Replaces N per-credential getRotationHistory calls. */
export const getRotationHistoryBulk = (credentialIds: string[], limit?: number) =>
  invoke<Record<string, RotationHistoryEntry[]>>("get_rotation_history_bulk", {
    credentialIds,
    limit: limit,
  });

export const getRotationStatus = (credentialId: string) =>
  invoke<RotationStatus>("get_rotation_status", { credentialId });

/** Batched: rotation status for every credential in one IPC round-trip. */
export const getAllRotationStatuses = () =>
  invoke<Record<string, RotationStatus>>("get_all_rotation_statuses", {});

export const rotateCredentialNow = (credentialId: string) =>
  invoke<string>("rotate_credential_now", { credentialId });

/** Rotate because an anomaly score asked for it. The backend rotates ONLY when
 *  the credential's enabled rotation policy opted in (`auto_rotate_on_anomaly`,
 *  off by default) and records the rotation as automatic with the reason;
 *  without the opt-in it rejects with kind `forbidden` and rotates nothing. */
export const rotateCredentialOnAnomaly = (credentialId: string, reason: string) =>
  invoke<string>("rotate_credential_now", { credentialId, anomalyReason: reason });

export const refreshCredentialOAuthNow = (credentialId: string) =>
  invoke<string>("refresh_credential_oauth_now", { credentialId });

// ============================================================================
// OAuth Token Lifetime Metrics
// ============================================================================

export const getOAuthTokenMetrics = (credentialId: string, limit?: number) =>
  invoke<OAuthTokenMetric[]>("get_oauth_token_metrics", { credentialId, limit });

export const getOAuthTokenLifetimeSummary = (credentialId: string) =>
  invoke<OAuthTokenLifetimeSummary>("get_oauth_token_lifetime_summary", { credentialId });
