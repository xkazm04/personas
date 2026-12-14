//! The incremental migration chain: every schema change made after the
//! initial consolidated schema, expressed as self-probing idempotent steps.
//!
//! There is no version table. Each `IncrementalMigration` decides for itself
//! whether it has already been applied (`has_column` / `has_table` /
//! `has_index` / a DDL-text probe) and `run_step` short-circuits when it has.
//! That makes the chain safe to re-run at every boot, which is exactly what
//! happens.
//!
//! **Order is the invariant.** The steps are not independent - later ones
//! assume earlier ones ran. The era modules below are contiguous slices of
//! one original 4,800-line function, and the driver calls them in that same
//! order. Adding a step means appending it to the LAST era module (or a new
//! one at the end); never insert into the middle and never reorder.

use rusqlite::Connection;

use personas_core::error::AppError;

mod support;

mod e01_execution_and_use_cases;
mod e02_credentials_and_audit_trails;
mod e03_p2p_and_telemetry;
mod e04_trigger_vocabulary_and_hot_paths;
mod e05_twin_and_memory_review;
mod e06_teams_and_sync;
mod e07_deliberation_and_scoring;
mod e08_sla_and_dev_tools;
mod e09_devices_and_provenance;
mod e10_reports_rename;
mod e11_persona_channel;
mod e12_shared_event_routes;
mod e13_execution_numeric_repair;
mod e14_project_team_invariant;
mod e15_memory_reaper_ledger;
mod e16_living_agent;
mod e17_restart_recovery;
mod e18_failure_classification;
mod e19_agent_manifest;
// Renumbered from e16/e17 when the two checkouts merged: both machines had
// claimed those ordinals. The step IDs inside are unchanged strings, so a
// database already migrated by either side is unaffected.
mod e20_persona_run_paging_index;
mod e21_chain_trace_ordering_index;
mod e22_dev_notes;
mod e23_model_requested;
mod e24_channel_authority;
mod e24_workspace_protection;
mod e25_workspace_charters;
mod e26_runner_task_worktree;
mod e27_idea_goal;
mod e28_retire_workspace_knowledge;
mod e29_execution_trace_cascade;
mod e30_dev_notes_milestone;
mod e31_notes_adopt_milestones;
mod e32_browser_sites;
mod e33_browser_sites_seed;
mod e34_lab_rating_scale;
mod e35_use_cases_auto_approve;
mod e36_fleet_queue;
mod e37_dispatch_order_retired;
mod e38_project_enabled;
mod e39_fleet_budgets;
mod e40_lab_eval_method;
mod e41_note_comments;
mod e42_workspace_team_binding;
mod e43_council;
mod e44_backlog_contract;
mod e45_one_idea_scale;
mod e46_feature_scenarios;
mod e46_webbuild_plans;
mod e47_remote_sessions;
mod e47_twin_setup_plan;
mod e48_registry_link;
mod e48_retire_competitions;
mod e49_curator_plan;
mod e50_curator_quiet;
mod e51_curator_request;
mod e52_curator_dispatch;
mod e53_curator_method;
mod e53_drop_auto_pr_columns;
mod e54_dev_lifecycle;
mod e55_twin_samples;
mod e56_claude_login_profiles;
mod e57_athena_session_flag;
mod e58_queue_lanes_and_bounds;
mod e59_dev_servers;
mod e60_review_execution_optional;
mod e61_council_run_mode;
mod e62_chat_session_tombstones;
mod e63_dev_lifecycle_runs;
mod e64_lifecycle_run_output;
mod e65_milestone_kind;
mod e66_device_mesh;
mod e67_mandate_envelope;
mod e68_orphan_archive;
mod e69_charter_mirror;
mod e70_team_assignment_paused;
mod e71_knowledge_annotation_types;
mod e72_scan_finding_contract;
mod e73_host_utilization;
mod e74_rotation_anomaly_opt_in;
mod e75_incident_continuation_outcome;
mod e76_mcp_env_values_out_of_definition;
mod e77_persona_events_source_index;
mod e78_memory_tombstones;

mod c01_plugin_tables;
mod c02_dev_goals_and_kpis;
mod c03_fleet_and_workspaces;
mod c04_milestones_and_autopilot;
mod c05_claude_accounts;
mod c06_retire_artist_research_lab;

#[cfg(test)]
mod tests;

/// Incremental migrations for columns added after the initial schema.
/// Uses "ADD COLUMN ... IF NOT EXISTS" equivalent via PRAGMA table_info check.
///
/// Each era runs to completion before the next begins; the concatenation of
/// their step sequences is byte-for-byte the sequence this function executed
/// when it was a single body.
pub(super) fn run_incremental(conn: &Connection) -> Result<(), AppError> {
    e01_execution_and_use_cases::run(conn)?;
    e02_credentials_and_audit_trails::run(conn)?;
    e03_p2p_and_telemetry::run(conn)?;
    e04_trigger_vocabulary_and_hot_paths::run(conn)?;
    e05_twin_and_memory_review::run(conn)?;
    e06_teams_and_sync::run(conn)?;
    e07_deliberation_and_scoring::run(conn)?;
    e08_sla_and_dev_tools::run(conn)?;
    e09_devices_and_provenance::run(conn)?;
    e10_reports_rename::run(conn)?;
    e11_persona_channel::run(conn)?;
    e12_shared_event_routes::run(conn)?;
    e13_execution_numeric_repair::run(conn)?;
    e14_project_team_invariant::run(conn)?;
    e15_memory_reaper_ledger::run(conn)?;
    e16_living_agent::run(conn)?;
    e17_restart_recovery::run(conn)?;
    e18_failure_classification::run(conn)?;
    e19_agent_manifest::run(conn)?;
    e20_persona_run_paging_index::run(conn)?;
    e21_chain_trace_ordering_index::run(conn)?;
    e22_dev_notes::run(conn)?;
    e23_model_requested::run(conn)?;
    e24_workspace_protection::run(conn)?;
    e24_channel_authority::run(conn)?;
    e25_workspace_charters::run(conn)?;
    e26_runner_task_worktree::run(conn)?;
    e27_idea_goal::run(conn)?;
    e28_retire_workspace_knowledge::run(conn)?;
    e29_execution_trace_cascade::run(conn)?;
    e30_dev_notes_milestone::run(conn)?;
    e31_notes_adopt_milestones::run(conn)?;
    e32_browser_sites::run(conn)?;
    e33_browser_sites_seed::run(conn)?;
    e34_lab_rating_scale::run(conn)?;
    e35_use_cases_auto_approve::run(conn)?;
    e36_fleet_queue::run(conn)?;
    e37_dispatch_order_retired::run(conn)?;
    e38_project_enabled::run(conn)?;
    e39_fleet_budgets::run(conn)?;
    e40_lab_eval_method::run(conn)?;
    e41_note_comments::run(conn)?;
    e42_workspace_team_binding::run(conn)?;
    e43_council::run(conn)?;
    e44_backlog_contract::run(conn)?;
    e45_one_idea_scale::run(conn)?;
    e46_feature_scenarios::run(conn)?;
    e47_remote_sessions::run(conn)?;
    e48_registry_link::run(conn)?;
    e49_curator_plan::run(conn)?;
    e50_curator_quiet::run(conn)?;
    e51_curator_request::run(conn)?;
    e52_curator_dispatch::run(conn)?;
    e46_webbuild_plans::run(conn)?;
    e47_twin_setup_plan::run(conn)?;
    e48_retire_competitions::run(conn)?;
    e53_curator_method::run(conn)?;
    e53_drop_auto_pr_columns::run(conn)?;
    e54_dev_lifecycle::run(conn)?;
    e55_twin_samples::run(conn)?;
    e56_claude_login_profiles::run(conn)?;
    e57_athena_session_flag::run(conn)?;
    e58_queue_lanes_and_bounds::run(conn)?;
    e59_dev_servers::run(conn)?;
    e60_review_execution_optional::run(conn)?;
    e61_council_run_mode::run(conn)?;
    e62_chat_session_tombstones::run(conn)?;
    e63_dev_lifecycle_runs::run(conn)?;
    e64_lifecycle_run_output::run(conn)?;
    e65_milestone_kind::run(conn)?;
    e66_device_mesh::run(conn)?;
    e67_mandate_envelope::run(conn)?;
    e68_orphan_archive::run(conn)?;
    e69_charter_mirror::run(conn)?;
    e70_team_assignment_paused::run(conn)?;
    e71_knowledge_annotation_types::run(conn)?;
    e72_scan_finding_contract::run(conn)?;
    e73_host_utilization::run(conn)?;
    e74_rotation_anomaly_opt_in::run(conn)?;
    e75_incident_continuation_outcome::run(conn)?;
    e76_mcp_env_values_out_of_definition::run(conn)?;
    e77_persona_events_source_index::run(conn)?;
    e78_memory_tombstones::run(conn)?;

    Ok(())
}

/// Ensure the composite_trigger_fires table exists for persisting suppression state.
pub fn ensure_composite_fires_table(conn: &Connection) -> Result<(), AppError> {
    c01_plugin_tables::run(conn)?;
    c02_dev_goals_and_kpis::run(conn)?;
    c03_fleet_and_workspaces::run(conn)?;
    c04_milestones_and_autopilot::run(conn)?;
    c05_claude_accounts::run(conn)?;
    c06_retire_artist_research_lab::run(conn)?;

    Ok(())
}
