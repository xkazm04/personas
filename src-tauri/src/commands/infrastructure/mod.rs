pub mod app_master_adopt;
/// The headless write-back door: how a dispatched App Master worker reports an
/// idea's outcome, files a backlog item, and declares or measures a KPI.
pub mod app_master_writeback;
/// The cross-project twin of `app_master_adopt`: the Architect of a workspace.
pub mod architect_adopt;
pub mod auth;
pub mod autopilot;
/// bp link: bp's shared focus and product table, read over loopback from Rust
/// (the webview cannot reach bp: CSP, CORS and bp's origin guard).
pub mod bp_link;
#[cfg(feature = "desktop")]
pub mod bridge_manifest;
pub mod byom;
pub mod cli_stderr;
pub mod cloud;
pub mod cloud_sync;
pub mod context_audit;
pub mod context_consolidate;
pub mod context_declaration;
pub mod context_fingerprints;
pub mod context_generation;
pub mod context_map_export;
pub mod dev_registries;
pub mod dev_tools;
pub mod dev_tools_http;
pub mod dev_workspaces;
pub mod feed_impact;
/// The headless App Master's write doors: milestones, goals, workspace
/// assignment, council ingest and tier (the routes live in `dev_tools_http`).
pub mod headless_doors;
/// The headless App Master state door: `/appmaster`'s beat, read by the App
/// Master readout and by the attention tick, which stands aside while it is fresh.
pub mod headless_master;
/// `POST /dev-tools/reports`: a headless App Master's report, its attachment
/// copies and the approval it raises.
pub mod headless_report;
/// Lens-scan doors: a product's lens-scan store read in place, decided / triaged
/// through lens-scan's own `store.mjs`, and runs started through `drive.mjs`.
pub mod lens_scan;
/// The `/note-task` skill's one gated door back into the app (the Notepad).
pub mod notepad_ingest;
pub mod replay_queue;
pub mod schema_vocabulary;

pub mod dev_servers;
pub mod director;
pub mod doc_rot;
pub mod gitlab;
pub mod idea_scanner;
pub mod incremental_scan;
pub mod kp_gig_policy;
pub mod kp_hire;
pub mod kpi_compose;
pub mod kpi_scan;
pub mod kpi_sim;
/// Lifecycle v2: each project's development practice (read, preset, install).
pub mod lifecycle;
pub mod llm_spend;
pub mod memory_health;
pub mod memory_ledger;
pub mod overnight;
pub mod project_scaffold;
pub mod provider_keys;
pub mod qwen_engine;
/// The registry's topology as the Council page draws it - a reader, beside
/// `registry_probe`, sharing its probe and its cache shape.
pub mod registry_galaxy;
pub mod registry_probe;
pub mod registry_sync;
pub mod registry_usage;
pub mod run_checkpoints;
pub mod scan_contract;
pub mod scraper;
pub mod settings;
pub mod setup;
pub mod skill_files;
pub mod skill_lessons;
pub mod skill_registry_export;
pub mod skill_runs;
pub mod skill_usage;
pub mod standards_scan;
pub mod static_scan;
pub mod system;
pub mod system_metrics;
pub mod system_ops;
pub mod task_executor;
pub mod tier_usage;
pub mod twin;
/// Twin Card v1.0: export / inspect / import a portable twin (spark twin-portable-blueprint).
pub mod twin_card;
/// Twin learn-from-sample: captured writing samples and their proposals (spark twin-portable-blueprint).
pub mod twin_sample;
/// The twin setup plan: a durable, planned guided setup (spark twin-setup-plan).
pub mod twin_setup;
pub mod twin_style;
pub mod twin_voice;
pub mod use_case_scan;
pub mod webbuild;
pub mod workflows;
