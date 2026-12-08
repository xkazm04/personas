use std::sync::Arc;
use tauri::State;

use crate::db::models::{
    CreateTeamInput, PersonaTeam, PersonaTeamConnection, PersonaTeamMember, PipelineRun,
    TeamCounts, UpdateTeamInput,
};
use crate::db::repos::resources::teams as repo;
use crate::engine::topology_heuristic;
use crate::engine::topology_types::TopologyBlueprint;
use crate::error::AppError;
use crate::ipc_auth::{require_auth, require_auth_sync};
use crate::AppState;

#[tauri::command]
pub fn list_teams(state: State<'_, Arc<AppState>>) -> Result<Vec<PersonaTeam>, AppError> {
    require_auth_sync(&state)?;
    repo::get_all(&state.db)
}

#[tauri::command]
pub fn get_team_counts(state: State<'_, Arc<AppState>>) -> Result<Vec<TeamCounts>, AppError> {
    require_auth_sync(&state)?;
    repo::get_all_team_counts(&state.db)
}

#[tauri::command]
pub fn get_team(state: State<'_, Arc<AppState>>, id: String) -> Result<PersonaTeam, AppError> {
    require_auth_sync(&state)?;
    repo::get_by_id(&state.db, &id)
}

#[tauri::command]
pub fn create_team(
    state: State<'_, Arc<AppState>>,
    input: CreateTeamInput,
) -> Result<PersonaTeam, AppError> {
    require_auth_sync(&state)?;
    repo::create(&state.db, input)
}

/// Wire (or repair) a team's intra-team handoff from its connection graph:
/// for each non-feedback edge S→T, create a `chain` trigger (emitter) + an
/// `event_listener` (receiver) on T so S's completion fires T. Idempotent —
/// only missing triggers are created. See `engine::team_handoff`. Used to fix
/// teams adopted before handoff-from-connections wiring existed.
#[tauri::command]
pub fn repair_team_handoff(
    state: State<'_, Arc<AppState>>,
    team_id: String,
) -> Result<crate::engine::team_handoff::HandoffWireResult, AppError> {
    require_auth_sync(&state)?;
    crate::engine::team_handoff::wire_team_handoff(&state.db, &team_id)
}

#[tauri::command]
pub fn update_team(
    state: State<'_, Arc<AppState>>,
    id: String,
    input: UpdateTeamInput,
) -> Result<PersonaTeam, AppError> {
    require_auth_sync(&state)?;
    repo::update(&state.db, &id, input)
}

#[tauri::command]
pub fn delete_team(state: State<'_, Arc<AppState>>, id: String) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    if repo::has_running_pipeline(&state.db, &id)? {
        return Err(AppError::Validation(
            "Cannot delete team while a pipeline is running. Please wait for the pipeline to finish or cancel it first.".into(),
        ));
    }
    // G8 hardening: dev_projects.team_id has no FK to persona_teams, so deleting a
    // project's canonical team would leave a dangling project→team pointer. Refuse
    // it — re-point or unlink the project first.
    if repo::is_linked_to_dev_project(&state.db, &id)? {
        return Err(AppError::Validation(
            "Cannot delete this team — it is a dev project's canonical team (dev_projects.team_id). Re-point the project to another team or unlink it first.".into(),
        ));
    }
    repo::delete(&state.db, &id)
}

#[tauri::command]
pub fn clone_team(
    state: State<'_, Arc<AppState>>,
    source_team_id: String,
) -> Result<PersonaTeam, AppError> {
    require_auth_sync(&state)?;
    repo::clone_team(&state.db, &source_team_id)
}

#[tauri::command]
pub fn list_team_members(
    state: State<'_, Arc<AppState>>,
    team_id: String,
) -> Result<Vec<PersonaTeamMember>, AppError> {
    require_auth_sync(&state)?;
    repo::get_members(&state.db, &team_id)
}

#[tauri::command]
pub fn add_team_member(
    state: State<'_, Arc<AppState>>,
    team_id: String,
    persona_id: String,
    role: Option<String>,
    position_x: Option<f64>,
    position_y: Option<f64>,
    config: Option<String>,
) -> Result<PersonaTeamMember, AppError> {
    require_auth_sync(&state)?;
    repo::add_member(
        &state.db,
        &team_id,
        &persona_id,
        role,
        position_x,
        position_y,
        config,
    )
}

#[tauri::command]
pub fn update_team_member(
    state: State<'_, Arc<AppState>>,
    id: String,
    role: Option<String>,
    position_x: Option<f64>,
    position_y: Option<f64>,
    config: Option<String>,
) -> Result<(), AppError> {
    require_auth_sync(&state)?;
    repo::update_member(&state.db, &id, role, position_x, position_y, config)
}

#[tauri::command]
pub fn remove_team_member(state: State<'_, Arc<AppState>>, id: String) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    repo::remove_member(&state.db, &id)
}

#[tauri::command]
pub fn list_team_connections(
    state: State<'_, Arc<AppState>>,
    team_id: String,
) -> Result<Vec<PersonaTeamConnection>, AppError> {
    require_auth_sync(&state)?;
    repo::get_connections(&state.db, &team_id)
}

#[tauri::command]
pub fn create_team_connection(
    state: State<'_, Arc<AppState>>,
    team_id: String,
    source_member_id: String,
    target_member_id: String,
    connection_type: Option<String>,
    condition: Option<String>,
    label: Option<String>,
) -> Result<PersonaTeamConnection, AppError> {
    require_auth_sync(&state)?;
    repo::create_connection(
        &state.db,
        &team_id,
        &source_member_id,
        &target_member_id,
        connection_type,
        condition,
        label,
    )
}

#[tauri::command]
pub fn update_team_connection(
    state: State<'_, Arc<AppState>>,
    id: String,
    connection_type: String,
) -> Result<(), AppError> {
    require_auth_sync(&state)?;
    repo::update_connection_type(&state.db, &id, &connection_type)
}

#[tauri::command]
pub fn delete_team_connection(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<bool, AppError> {
    require_auth_sync(&state)?;
    repo::delete_connection(&state.db, &id)
}

// ============================================================================
// Pipeline Runs
// ============================================================================

#[tauri::command]
pub fn list_pipeline_runs(
    state: State<'_, Arc<AppState>>,
    team_id: String,
) -> Result<Vec<PipelineRun>, AppError> {
    require_auth_sync(&state)?;
    repo::list_pipeline_runs(&state.db, &team_id)
}

// ============================================================================
// Topology
// ============================================================================

#[tauri::command]
pub fn suggest_topology(
    state: State<'_, Arc<AppState>>,
    query: String,
    team_id: Option<String>,
) -> Result<TopologyBlueprint, AppError> {
    require_auth_sync(&state)?;
    use crate::db::repos::core::personas as persona_repo;

    let personas = persona_repo::get_all(&state.db)?;
    let existing_member_ids: Vec<String> = if let Some(ref tid) = team_id {
        repo::get_members(&state.db, tid)?
            .iter()
            .map(|m| m.persona_id.clone())
            .collect()
    } else {
        vec![]
    };

    Ok(topology_heuristic::suggest_topology(
        &query,
        &personas,
        &existing_member_ids,
    ))
}

/// Call class for team building: a strict JSON topology from an intent. Model
/// and effort come from the class table (`personas_core::model_class`).
const TEAM_BUILDER_CLASS: personas_core::model_class::CallClass =
    personas_core::model_class::CallClass::StructuredJson;
const TEAM_BUILDER_TIMEOUT_SECS: u64 = 120;

/// Shared helper that runs the LLM topology pipeline: builds the prompt, calls
/// Claude, parses the response, and falls back to keyword-based topology when
/// the LLM returns empty members.
async fn run_llm_topology_request(
    db: &crate::db::DbPool,
    query: &str,
    existing_member_ids: &[String],
    empty_output_msg: &str,
) -> Result<TopologyBlueprint, AppError> {
    use crate::commands::credentials::ai_artifact_flow::run_claude_prompt;
    use crate::db::repos::communication::reviews as review_repo;
    use crate::db::repos::core::personas as persona_repo;
    use crate::engine::cli_process::{headless_claude_args, with_escalation, AttemptError};
    use crate::engine::llm_topology;

    let personas = persona_repo::get_all(db)?;
    let templates = review_repo::get_reviews(db, None, Some(50))?;

    let prompt_text =
        llm_topology::build_llm_topology_prompt(query, &personas, &templates, existing_member_ids);

    let personas_ref = &personas;
    let attempt = with_escalation(TEAM_BUILDER_CLASS, |route| {
        let prompt_text = prompt_text.clone();
        async move {
            let cli_args = headless_claude_args(
                route.model,
                route.effort,
                &["--max-turns".to_string(), "1".to_string()],
            );
            let output_text = run_claude_prompt(
                prompt_text,
                &cli_args,
                TEAM_BUILDER_TIMEOUT_SECS,
                empty_output_msg,
            )
            .await
            .map_err(|e| AttemptError::Fatal(AppError::Internal(e)))?;

            match llm_topology::parse_llm_topology_response(&output_text, personas_ref) {
                Some(bp) if !bp.members.is_empty() => Ok(bp),
                Some(_) => Err(AttemptError::BadOutput(
                    "topology response named no members".into(),
                )),
                None => Err(AttemptError::BadOutput(
                    "topology response did not parse".into(),
                )),
            }
        }
    })
    .await;

    match attempt {
        Ok(bp) => Ok(bp),
        // The output was rejected on every route: the keyword heuristic is the
        // site's long-standing fallback for an unusable answer.
        Err(AppError::Validation(_)) => Ok(topology_heuristic::suggest_topology(
            query,
            &personas,
            existing_member_ids,
        )),
        Err(e) => Err(e),
    }
}

#[tauri::command]
pub async fn suggest_topology_llm(
    state: State<'_, Arc<AppState>>,
    query: String,
    team_id: Option<String>,
) -> Result<TopologyBlueprint, AppError> {
    require_auth(&state).await?;

    let existing_member_ids: Vec<String> = if let Some(ref tid) = team_id {
        repo::get_members(&state.db, tid)?
            .iter()
            .map(|m| m.persona_id.clone())
            .collect()
    } else {
        vec![]
    };

    run_llm_topology_request(
        &state.db,
        &query,
        &existing_member_ids,
        "Claude produced no output for team composition",
    )
    .await
}
