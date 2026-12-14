use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::lifecycle::RotationEntryStatus;

// ============================================================================
// Credential Rotation Policy
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CredentialRotationPolicy {
    pub id: String,
    pub credential_id: String,
    pub enabled: bool,
    pub rotation_interval_days: i32,
    pub policy_type: String,
    pub last_rotated_at: Option<String>,
    pub next_rotation_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Whether an anomaly classification (`PreemptiveRotation` /
    /// `RotateThenAlert`) may rotate this credential unattended. OFF by
    /// default: without this opt-in an anomaly only notifies.
    #[serde(default)]
    pub auto_rotate_on_anomaly: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CreateRotationPolicyInput {
    pub credential_id: String,
    pub rotation_interval_days: Option<i32>,
    pub policy_type: Option<String>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct UpdateRotationPolicyInput {
    pub enabled: Option<bool>,
    pub rotation_interval_days: Option<i32>,
    /// Opt this policy in to (or out of) anomaly-driven automatic rotation.
    /// Absent leaves it unchanged.
    #[serde(default)]
    #[ts(optional)]
    pub auto_rotate_on_anomaly: Option<bool>,
}

// ============================================================================
// Credential Rotation History
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CredentialRotationEntry {
    pub id: String,
    pub credential_id: String,
    pub rotation_type: String,
    pub status: RotationEntryStatus,
    pub detail: Option<String>,
    pub created_at: String,
}
