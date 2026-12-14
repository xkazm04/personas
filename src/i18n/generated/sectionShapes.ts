// ============================================================================
// AUTO-GENERATED FROM src/i18n/locales/en.json — DO NOT EDIT BY HAND.
// Regenerate with: node scripts/i18n/gen-types.mjs
// Runs automatically in predev/prebuild (see scripts/run-codegen.mjs).
//
// The group STRUCTURE of every section, with all strings dropped. Used as the
// fallback for a section whose chunk has not landed yet, so that a nested read
// (`t.shared.sidebar_extra.whats_new_update`) resolves to `undefined` and
// renders blank, instead of throwing on a property read off `undefined`.
// ============================================================================

export const SECTION_SHAPES: Readonly<Record<string, Record<string, unknown>>> =
  Object.freeze({
  "monitor": {},
  "common": {},
  "council": {
    "galaxy": {},
    "bench": {},
    "table": {},
    "gate": {},
    "evidence": {},
    "state": {},
    "trust": {},
    "member": {},
    "variant": {},
    "fused": {},
    "cta": {},
    "lanes": {},
    "verdict": {}
  },
  "features": {},
  "chrome": {
    "system_load": {},
    "shortcuts": {}
  },
  "sidebar": {},
  "home": {
    "get_started": {},
    "resume": {},
    "setup": {},
    "nav_status": {},
    "learning": {},
    "setup_stepper": {},
    "welcome_layout": {},
    "roadmap": {},
    "fleet": {},
    "since_left": {},
    "nav": {
      "overview": {},
      "personas": {},
      "events": {},
      "credentials": {},
      "design-reviews": {},
      "team": {},
      "teams": {},
      "cloud": {},
      "settings": {},
      "plugins": {}
    },
    "icon_showcase": {}
  },
  "agents": {
    "share": {},
    "design_subtabs": {},
    "manifest": {},
    "kp_requirements": {},
    "parameters_card": {},
    "editor_empty": {},
    "glyph_dim_label": {},
    "glyph_dim_desc": {},
    "persona_groups_rail": {},
    "editor": {
      "tabs": {}
    },
    "header": {},
    "filters": {},
    "executions": {
      "dry_run": {}
    },
    "lab": {},
    "design": {},
    "connectors": {},
    "use_cases": {},
    "chat_thread": {},
    "matrix_entry": {},
    "build_simulate": {},
    "config_popup": {},
    "overview_columns": {},
    "health_indicator": {},
    "view_presets": {},
    "activity": {},
    "settings_status": {},
    "tool_runner": {},
    "health_check": {},
    "health_digest": {},
    "health_score": {},
    "overview_actions": {},
    "duplicate": {},
    "persona_list": {},
    "life": {},
    "editor_ui": {},
    "messaging_picker": {
      "field_labels": {},
      "field_placeholders": {}
    },
    "overview": {},
    "sidebar": {},
    "preview": {},
    "creation": {},
    "status": {},
    "editor_chrome": {},
    "tools": {},
    "assign": {},
    "role_card": {},
    "channel_picker": {},
    "connector_picker": {},
    "policy_picker": {},
    "table_selector": {},
    "trigger_popover": {},
    "use_case": {},
    "builder_action": {},
    "builder_preview": {},
    "dry_run": {},
    "identity_preview": {},
    "build_review": {},
    "connectors_cell": {},
    "dimension_edit": {},
    "quick_config": {},
    "events_panel": {},
    "matrix_cred_picker": {},
    "services_panel": {},
    "spatial_question": {},
    "table_picker": {},
    "build_webhook_source": {},
    "build_reference": {},
    "workflow_upload": {},
    "onboarding": {
      "checklist": {}
    },
    "template_picker": {},
    "persona_overview": {},
    "overview_empty": {},
    "overview_batch": {},
    "overview_menu": {},
    "overview_toolbar": {},
    "chat": {},
    "advisory": {},
    "ops": {},
    "ops_run": {},
    "ops_lab": {},
    "ops_health": {},
    "ops_assertions": {},
    "health_tab": {},
    "matrix_tab": {},
    "prompt_editor": {},
    "custom_sections": {},
    "activity_filters": {},
    "design_preview": {},
    "change_history": {
      "sources": {},
      "fields": {}
    },
    "assertions": {},
    "brain": {},
    "responsibilities": {},
    "promote_preview": {},
    "lifecycle_notify": {}
  },
  "director": {},
  "vault": {
    "import": {
      "intervals": {}
    },
    "features": {
      "anomaly": {},
      "intelligence": {},
      "rotation_policy": {},
      "rotation_badge": {},
      "audit": {}
    },
    "negotiator": {},
    "card": {},
    "forms": {},
    "type_picker": {},
    "schema_configs": {
      "mcp": {},
      "custom": {},
      "database": {}
    },
    "body": {},
    "auto_cred": {},
    "design_modal": {},
    "playground": {},
    "playground_extra": {},
    "ingest": {},
    "databases": {},
    "dependencies": {},
    "shared": {},
    "manager": {},
    "breadcrumb": {},
    "broker": {},
    "credential_card": {},
    "setup_kind": {},
    "vault_badge": {},
    "delete_dialog": {},
    "intelligence_tab": {},
    "reauth_banner": {},
    "rotation_section": {},
    "event_config": {},
    "credential_forms": {},
    "cli_panel": {},
    "audit_log": {},
    "credential_import": {},
    "empty_state": {},
    "credential_list": {},
    "foraging": {},
    "desktop_discovery": {
      "capabilities": {}
    },
    "picker_section": {},
    "schemas": {},
    "connector_categories": {},
    "design_helpers": {},
    "design_phases": {},
    "auto_cred_extra": {},
    "negotiator_extra": {},
    "workspace_panel": {},
    "gateway": {},
    "pending_auth": {},
    "health": {},
    "list": {},
    "connector": {},
    "vector": {},
    "desktop": {},
    "graph": {},
    "wizard": {},
    "bulk_healthcheck": {},
    "health_bar": {},
    "card_body": {},
    "card_details": {},
    "token_metrics": {},
    "wizard_detect": {},
    "autopilot": {},
    "cli_capture": {},
    "rotation_insight": {},
    "connector_attention": {},
    "resource_picker": {},
    "remediation_notify": {}
  },
  "deliberation": {},
  "deployment": {
    "status": {},
    "api_playground": {},
    "connection": {},
    "deployments_panel": {},
    "reconcile": {},
    "exec_detail": {},
    "oauth_panel": {},
    "trigger_form": {},
    "chart": {},
    "deploy_card": {},
    "tabs": {},
    "cloud_status": {},
    "history": {},
    "schedules": {},
    "dashboard": {}
  },
  "sharing": {},
  "overview": {
    "filters": {},
    "incidents": {
      "ledger": {}
    },
    "observability": {
      "error_recovery": {}
    },
    "memories": {
      "form": {}
    },
    "memory_review": {},
    "sla": {},
    "dashboard": {},
    "provenance": {},
    "review": {
      "auto_resolved": {}
    },
    "cockpit": {},
    "events": {
      "type_labels": {}
    },
    "health": {},
    "leaderboard": {},
    "observability_extra": {},
    "widgets": {},
    "llm_spend": {},
    "athena": {},
    "activity": {},
    "analytics_dashboard": {},
    "sla_card": {},
    "realtime_page": {},
    "memory_form": {},
    "memory_filter": {},
    "memory_actions": {},
    "memory_conflict": {},
    "observability_charts": {},
    "health_extra": {},
    "system_health": {},
    "review_extra": {},
    "heatmap": {},
    "detail_modal": {},
    "metric_help_popover": {},
    "install_button": {},
    "section_card": {},
    "metrics_cards": {},
    "event_log_item": {},
    "burn_rate_extra": {},
    "cascade": {},
    "predictive_alerts_extra": {},
    "focused_decision": {},
    "review_focus": {},
    "memory_card": {},
    "memory_detail": {},
    "memory_table": {},
    "review_results": {},
    "anomaly_drilldown_extra": {},
    "healing_issue_modal": {},
    "healing_issues_panel": {},
    "healing_timeline": {},
    "ipc_panel": {},
    "system_trace_extra": {},
    "event_log_sidebar": {},
    "chart_error": {},
    "realtime_idle": {},
    "day_range": {},
    "event_detail_drawer": {},
    "realtime_stats": {},
    "bus_lane": {},
    "health_dashboard": {},
    "heartbeats": {},
    "popup_fields": {},
    "usage_filters": {},
    "healing_summary": {},
    "healing_effectiveness": {},
    "fleet_optimization": {},
    "attention_loop": {},
    "upcoming_routines": {},
    "trend": {},
    "errorRecovery": {},
    "emptyState": {},
    "realtime": {},
    "executions": {},
    "workflows": {},
    "schedules": {},
    "frequency_editor": {},
    "recovery": {},
    "conflicts": {},
    "execution_metrics": {},
    "execution_list": {},
    "analytics": {},
    "usage": {},
    "cron_agents": {},
    "timeline": {},
    "realtime_viz": {},
    "cards": {},
    "saved_views": {
      "errors": {}
    },
    "activity_timeline": {},
    "widgets_extra": {},
    "remote_control_card": {},
    "resume_setup_card": {},
    "bulk_action_bar": {},
    "review_inbox": {},
    "event_bus_overlay": {},
    "event_bus_filter": {},
    "crash_logs": {},
    "events_list": {},
    "dashboard_home": {},
    "fleet_optimization_card": {},
    "day_range_picker": {},
    "reports": {
      "columns": {}
    },
    "reports_view": {},
    "vault_activity": {
      "kinds": {}
    },
    "memories_ui": {},
    "mission_layers": {},
    "ai_healing_overlay": {}
  },
  "matrix_v3": {},
  "templates": {
    "presets": {},
    "gallery": {},
    "actions": {},
    "detail": {},
    "detail_overview": {},
    "adoption": {
      "matrix_fallbacks": {},
      "time_presets": {},
      "weekdays": {},
      "cron_descriptions": {},
      "trigger_descriptions": {}
    },
    "choose": {},
    "connect": {},
    "build": {},
    "quick_adopt": {},
    "data": {},
    "tune": {},
    "review_policy": {},
    "memory": {},
    "create": {},
    "review": {},
    "sandbox": {},
    "page": {},
    "explore": {},
    "opportunities": {},
    "recommended": {},
    "trending": {},
    "empty": {},
    "banners": {},
    "search": {},
    "list": {},
    "row_actions": {},
    "connector_readiness": {},
    "detail_modal": {},
    "overview_tab": {},
    "review_detail": {},
    "rebuild_modal": {},
    "preview_modal": {},
    "expanded": {},
    "questionnaire": {
      "category_labels": {}
    },
    "sandbox_banner": {},
    "n8n": {},
    "diagram": {},
    "design": {
      "summary": {}
    },
    "card": {},
    "compare": {},
    "matrix_grid": {},
    "adopt_modal": {
      "error_policy": {}
    },
    "scan": {},
    "team_synthesis": {},
    "matrix_variants": {},
    "chronology": {},
    "diagrams": {},
    "generation": {},
    "connector_edit": {},
    "trigger_edit": {},
    "preset_edit": {},
    "test_report": {},
    "complexity": {},
    "bg_notify": {}
  },
  "triggers": {
    "builder": {},
    "studio": {},
    "subscription_list": {},
    "type_selector": {},
    "schedule": {},
    "add": {},
    "detail": {},
    "list": {},
    "config": {},
    "countdown": {},
    "polling": {},
    "webhook": {},
    "file_watcher": {},
    "clipboard": {},
    "app_focus": {},
    "event_listener": {},
    "composite": {},
    "rate_limit": {},
    "dry_run": {},
    "unattended": {},
    "arm_state": {},
    "pending_approval": {},
    "build_validation": {},
    "marketplace": {},
    "author_gate": {}
  },
  "remote_approval": {},
  "settings": {
    "search": {
      "tabs": {}
    },
    "account": {
      "cloud_sync_tables": {}
    },
    "appearance": {},
    "notifications": {
      "webhook_subscriptions_provider_labels": {}
    },
    "athenaTiers": {},
    "engine": {},
    "ambient": {},
    "byom": {},
    "admin": {},
    "portability": {
      "proto": {}
    },
    "config": {},
    "limits": {},
    "recent_change": {},
    "history": {
      "categories": {}
    },
    "api_keys": {},
    "appearance_extra": {},
    "quality_gates": {}
  },
  "design": {
    "stages": {}
  },
  "onboarding": {
    "tours": {}
  },
  "system_health": {},
  "errors": {},
  "error_registry": {},
  "empty_states": {},
  "consent": {},
  "schedules": {
    "cron_presets": {}
  },
  "recipes_catalog": {},
  "explore": {},
  "foundry": {},
  "recipes": {
    "composer_suggestion": {}
  },
  "agent_lab": {},
  "execution_status": {},
  "status_tokens": {
    "verdict": {},
    "chain_stop": {},
    "error_category": {},
    "tool_error_kind": {},
    "execution": {},
    "simple": {},
    "event": {},
    "automation": {},
    "severity": {},
    "priority": {},
    "healing_status": {},
    "healing_category": {},
    "connector_status": {},
    "task_phase": {},
    "forage_confidence": {},
    "capability_risk": {},
    "goal_state": {},
    "test": {},
    "dev": {},
    "circuit_breaker": {},
    "deployment": {},
    "delivery": {},
    "rotation": {},
    "thinking": {},
    "build": {},
    "remote_job": {},
    "event_reason": {},
    "kb_document": {},
    "memory_tier": {},
    "span_type": {},
    "memory_action": {},
    "memory_category": {},
    "event_source": {},
    "event_origin": {}
  },
  "project_overview": {},
  "plugins": {
    "fleet_quick_dispatch": {},
    "fleet": {},
    "drive": {
      "finder": {}
    },
    "artist": {},
    "dev_tools": {
      "workspaces": {},
      "registry": {}
    },
    "doc_signing": {},
    "obsidian_brain": {},
    "artist_gallery": {},
    "artist_media_studio": {},
    "dev_lifecycle": {},
    "dev_projects": {},
    "dev_runner": {},
    "dev_scanner": {},
    "dev_triage": {},
    "ocr": {},
    "dev_context": {},
    "obsidian": {},
    "research_lab": {},
    "scraper": {
      "step_labels": {},
      "step_hints": {}
    },
    "contest": {
      "ledger": {
        "state": {},
        "station": {},
        "dim": {},
        "station_status": {}
      }
    }
  },
  "athena": {
    "standup": {
      "rev": {},
      "voice": {},
      "since": {},
      "machine": {},
      "state": {},
      "row": {},
      "cards": {},
      "groups": {
        "decide": {},
        "agents": {},
        "waits": {},
        "blank": {},
        "filler": {},
        "refused": {}
      },
      "footer": {},
      "rules": {
        "classes": {},
        "notes": {}
      },
      "dossier": {},
      "keys": {},
      "actions": {},
      "console": {
        "col": {},
        "meter": {},
        "machine": {},
        "decision": {},
        "today": {},
        "detail": {},
        "footer": {},
        "kinds": {}
      },
      "chat": {},
      "arm_confirm": {}
    },
    "orchestration": {}
  },
  "media_studio": {},
  "research_lab": {},
  "event_types": {},
  "connector_roles": {},
  "connector_licensing": {},
  "alerts": {},
  "deploy_errors": {},
  "tiers": {},
  "models": {},
  "process_labels": {},
  "eval_strategies": {},
  "feedback_labels": {},
  "execution": {},
  "gitlab": {},
  "pipeline": {
    "preset": {},
    "assignments": {},
    "team_studio": {}
  },
  "shared": {
    "draft_editor": {},
    "forms_extra": {},
    "reasoning_trace": {},
    "sidebar_extra": {},
    "execution_detail": {},
    "surface": {},
    "progress_extra": {},
    "terminal_extra": {},
    "use_cases_extra": {},
    "kanban": {},
    "rich_markdown": {},
    "business_outcome": {}
  },
  "releases": {
    "whats_new": {}
  },
  "twin": {
    "setup": {
      "mode": {},
      "checklist": {},
      "generatorError": {},
      "voice": {},
      "fields": {},
      "proposal": {
        "kind": {}
      },
      "desk": {},
      "stage": {},
      "studio": {}
    },
    "hub": {
      "counts": {},
      "lanes": {},
      "sources": {},
      "entry": {},
      "kinds": {},
      "status": {},
      "reasons": {},
      "desk": {},
      "history": {},
      "knowledge": {},
      "reply": {},
      "errors": {},
      "toasts": {}
    },
    "emptyState": {},
    "channels": {},
    "training": {},
    "profiles": {},
    "wizard": {},
    "progress": {},
    "status": {},
    "slots": {},
    "hero": {},
    "selector": {},
    "identity": {},
    "style": {
      "panel": {},
      "gallery": {},
      "roll": {},
      "pins": {},
      "preview": {},
      "origin": {},
      "create": {},
      "dims": {
        "formality": {},
        "warmth": {},
        "humor": {},
        "energy": {},
        "length": {},
        "directness": {},
        "expressiveness": {},
        "detail": {}
      },
      "presets": {
        "executive-brief": {},
        "polished-professional": {},
        "consultative-expert": {},
        "plainspoken-direct": {},
        "warm-helpful": {},
        "friendly-casual": {},
        "empathic-listener": {},
        "upbeat-cheerleader": {},
        "witty-wry": {},
        "close-informal": {}
      }
    },
    "experience": {
      "forge": {},
      "table": {},
      "slots": {
        "identity": {},
        "tone": {},
        "channels": {},
        "memories": {}
      },
      "dictation": {},
      "offers": {},
      "sheet": {},
      "deck": {
        "tiers": {}
      },
      "studio": {},
      "notices": {},
      "launch": {},
      "plan": {},
      "openers": {}
    },
    "blueprint": {
      "sections": {},
      "sectionHints": {},
      "variants": {},
      "metrics": {},
      "tiers": {},
      "kinds": {},
      "states": {},
      "delta": {},
      "nav": {},
      "variantCopy": {
        "drafting": {},
        "strata": {}
      }
    },
    "detail": {},
    "card": {},
    "samples": {}
  },
  "radio": {},
  "cockpit": {
    "inbox": {}
  },
  "kpis": {
    "overview": {
      "variant_labels": {},
      "band_labels": {},
      "moves": {
        "reasons": {},
        "gaps": {}
      }
    },
    "measurement_source": {},
    "env_labels": {}
  },
  "planner": {
    "actions": {}
  },
  "auth": {},
  "debt": {},
  "mastermind": {},
  "ship": {},
  "studio": {
    "guide": {}
  },
  "notepad": {},
  "browser": {
    "whitelist": {},
    "servers": {
      "tiles": {}
    },
    "add_site": {},
    "webview": {},
    "twin": {
      "learn": {}
    }
  },
  "companions": {
    "nav": {},
    "state": {},
    "blocker": {},
    "identity": {},
    "landing": {},
    "setup": {
      "curator_level": {},
      "curator_level_gloss": {}
    },
    "errors": {},
    "blueprint": {
      "channel": {},
      "state": {},
      "engine": {},
      "kind": {},
      "keys": {},
      "reach": {},
      "console": {
        "lane": {},
        "request_state": {},
        "lane_tag": {}
      },
      "gaps": {
        "growth_verdict": {},
        "metric": {},
        "kind": {}
      }
    },
    "process": {
      "dial": {},
      "watershed": {}
    }
  },
  "decisionCenter": {
    "blueprint": {},
    "lens": {},
    "build": {},
    "evidence": {},
    "release": {}
  }
} as Record<string, Record<string, unknown>>);
