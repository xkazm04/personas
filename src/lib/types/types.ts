/**
 * Frontend types for the Persona Agent System.
 * Bridges Rust ts-rs bindings to the shapes components expect.
 */

// -- Re-export Rust binding types --------------
import type { Persona } from "@/lib/bindings/Persona";
import type { PersonaToolDefinition } from "@/lib/bindings/PersonaToolDefinition";
import type { PersonaTool } from "@/lib/bindings/PersonaTool";
import type { PersonaTrigger } from "@/lib/bindings/PersonaTrigger";
import type { PersonaExecution } from "@/lib/bindings/PersonaExecution";
import type { PersonaCredential } from "@/lib/bindings/PersonaCredential";
import type { CredentialEvent } from "@/lib/bindings/CredentialEvent";
import type { PersonaEvent } from "@/lib/bindings/PersonaEvent";
import type { PersonaEventSubscription } from "@/lib/bindings/PersonaEventSubscription";
import type { PersonaReport as RawPersonaReport } from "@/lib/bindings/PersonaReport";
import type { PersonaMetricsSnapshot } from "@/lib/bindings/PersonaMetricsSnapshot";
import type { PersonaPromptVersion } from "@/lib/bindings/PersonaPromptVersion";
import type { PersonaHealingIssue } from "@/lib/bindings/PersonaHealingIssue";
import type { PersonaMemory } from "@/lib/bindings/PersonaMemory";
import type { PersonaTeam } from "@/lib/bindings/PersonaTeam";
import type { PersonaTeamMember } from "@/lib/bindings/PersonaTeamMember";
import type { PersonaDesignReview } from "@/lib/bindings/PersonaDesignReview";
import type { ConnectorDefinition as RawConnectorDefinition } from "@/lib/bindings/ConnectorDefinition";
import { parseJsonOrDefault } from "@/lib/utils/parseJson";

export type {
  Persona,
  PersonaToolDefinition,
  PersonaTool,
  PersonaTrigger,
  PersonaExecution,
  PersonaCredential,
  CredentialEvent,
  PersonaEvent,
  PersonaEventSubscription,
  PersonaMetricsSnapshot,
  PersonaPromptVersion,
  PersonaHealingIssue,
  PersonaMemory,
  PersonaTeam,
  PersonaTeamMember,
  PersonaDesignReview,
  RawConnectorDefinition,
};

// -- Frontend Enriched Types --------------------------------------------

/** Persona with associated tools, triggers, and event subscriptions */
export interface PersonaWithDetails extends Persona {
  tools: PersonaToolDefinition[];
  triggers: PersonaTrigger[];
  subscriptions?: PersonaEventSubscription[];
  automations?: import("@/lib/bindings/PersonaAutomation").PersonaAutomation[];
  /** Non-empty when one or more sub-resource queries failed during load. */
  warnings?: string[];
}

/** Credential metadata (without encrypted data) */
export interface CredentialMetadata {
  id: string;
  name: string;
  service_type: string;
  /**
   * camelCase mirror of `service_type`. Lets `CredentialMetadata[]` satisfy
   * `CredentialLike[]` (and structural callers that read `serviceType`)
   * without renaming all 80+ snake-case read sites in one go. Both fields
   * carry the same value; remove one when the broader CredentialMetadata
   * → bindings migration lands.
   */
  serviceType: string;
  metadata: string | null;
  healthcheck_last_success: boolean | null;
  healthcheck_last_message: string | null;
  healthcheck_last_tested_at: string | null;
  healthcheck_last_success_at: string | null;
  /**
   * Typed probe state persisted by `persist_probe_state` (engine/healthcheck.rs).
   * `unverifiable` means no live probe of any kind exists for this connector, so
   * a green "healthy" would be a claim nothing actually checked. Null on
   * credentials last tested before the token was introduced — fall back to
   * `healthcheck_last_success`.
   */
  healthcheck_last_state: 'verified' | 'unverifiable' | 'failed' | null;
  oauth_refresh_count: number;
  oauth_last_refresh_at: string | null;
  oauth_token_expires_at: string | null;
  usage_count: number;
  last_used_at: string | null;
  /**
   * User-picked sub-resources keyed by `ResourceSpec.id`. Each value is an
   * array of `{id, label, sublabel?, meta?}` items. `null` = broad scope (no
   * scope picker has been completed). Empty object `{}` = picker opened and
   * skipped. Used by adoption questionnaire's `requires_resource` filter.
   *
   * Renamed (vs the wire field `scoped_resources` on PersonaCredential which
   * is `string | null`) so structurally-typed code that passes
   * `CredentialMetadata[]` into helpers expecting `PersonaCredential[]` keeps
   * working — the parsed object form is exposed under a distinct property.
   */
  scopedResources: Record<string, Array<{ id: string; label: string; sublabel?: string; meta?: Record<string, unknown> }>> | null;
  created_at: string;
  updated_at: string;
}

/** Map a raw PersonaCredential to CredentialMetadata (strip encrypted fields) */
export function toCredentialMetadata(c: PersonaCredential): CredentialMetadata {
  const parsedMetadata = parseJsonOrDefault<Record<string, unknown> | null>(c.metadata, null);

  const lastSuccess = typeof parsedMetadata?.healthcheck_last_success === "boolean"
    ? parsedMetadata.healthcheck_last_success
    : null;
  const lastMessage = typeof parsedMetadata?.healthcheck_last_message === "string"
    ? parsedMetadata.healthcheck_last_message
    : null;
  const lastTestedAt = typeof parsedMetadata?.healthcheck_last_tested_at === "string"
    ? parsedMetadata.healthcheck_last_tested_at
    : null;
  const lastSuccessAt = typeof parsedMetadata?.healthcheck_last_success_at === "string"
    ? parsedMetadata.healthcheck_last_success_at
    : null;
  const lastState = parsedMetadata?.healthcheck_last_state === "verified"
    || parsedMetadata?.healthcheck_last_state === "unverifiable"
    || parsedMetadata?.healthcheck_last_state === "failed"
    ? parsedMetadata.healthcheck_last_state
    : null;
  const oauthRefreshCount = typeof parsedMetadata?.oauth_refresh_count === "number"
    ? parsedMetadata.oauth_refresh_count
    : 0;
  const oauthLastRefreshAt = typeof parsedMetadata?.oauth_last_refresh_at === "string"
    ? parsedMetadata.oauth_last_refresh_at
    : null;
  const oauthTokenExpiresAt = typeof parsedMetadata?.oauth_token_expires_at === "string"
    ? parsedMetadata.oauth_token_expires_at
    : null;
  const usageCount = typeof parsedMetadata?.usage_count === "number"
    ? parsedMetadata.usage_count
    : 0;

  const scopedResources = c.scopedResources
    ? parseJsonOrDefault<CredentialMetadata['scopedResources']>(c.scopedResources, null)
    : null;

  return {
    id: c.id,
    name: c.name,
    service_type: c.serviceType,
    serviceType: c.serviceType,
    metadata: c.metadata,
    healthcheck_last_success: lastSuccess,
    healthcheck_last_message: lastMessage,
    healthcheck_last_tested_at: lastTestedAt,
    healthcheck_last_success_at: lastSuccessAt,
    healthcheck_last_state: lastState,
    oauth_refresh_count: oauthRefreshCount,
    oauth_last_refresh_at: oauthLastRefreshAt,
    oauth_token_expires_at: oauthTokenExpiresAt,
    usage_count: usageCount,
    last_used_at: c.lastUsedAt,
    scopedResources,
    created_at: c.createdAt,
    updated_at: c.updatedAt,
  };
}

/**
 * Optional UI/UX metadata stored alongside a connector's structural fields.
 *
 * Set in `src-tauri/src/db/builtin_connectors.rs` (Rust seeders) and read
 * across the frontend catalog. Every key is OPTIONAL — connectors carry
 * only the keys they need. The shape is documented here as the canonical
 * frontend contract; if you add a new key to a Rust seeder, declare it
 * here and update parseConnectorMetadata() so consumers get type-safety.
 */
export interface ConnectorMetadata {
  /** e.g. 'oauth' | 'api_key' | 'builtin' | 'none' — drives form selection. */
  auth_type?: string;
  /** Friendly label shown next to the auth section ("Credential", "API Key"…). */
  auth_type_label?: string;
  /**
   * Multi-method connectors (e.g. cloud APIs supporting both OAuth + API key).
   * The exact shape varies per consumer (TemplateFormBody and
   * CredentialTemplateForm declare their own local AuthVariant types) — kept
   * as unknown[] here so callers cast to their local shape after the
   * Array.isArray check that parseConnectorMetadata already performs.
   */
  auth_variants?: unknown[];
  /** Markdown body shown in the SetupGuideSection. */
  setup_guide?: string;
  /** Markdown rendered inside the auto-setup wizard step. */
  setup_instructions?: string;
  /** External documentation link. */
  docs_url?: string;
  /** Short one-line summary shown on the catalog card. */
  summary?: string;
  /** When true, the connector exposes a `template_*` flow in design surfaces. */
  template_enabled?: boolean;
  /** Used by getLicenseTier — 'free' | 'freemium' | 'paid' | 'enterprise'. */
  pricing_tier?: string;
  /** Origin tag — e.g. 'cli' for credentials authored via the CLI panel. */
  source?: string;
  /**
   * Marker that the credential form needs a runtime data fetch to populate
   * a field's options. Today only `"twin"` is wired — the modal loads
   * existing TwinProfile rows so each binding points to a real profile.
   */
  requires_picker?: string;
}

/**
 * Coerce raw `connector.metadata` JSON into a typed ConnectorMetadata view.
 *
 * The Rust → TS bridge gives us `Record<string, unknown> | null`; this
 * helper does the typeof checks once and exposes only the keys we know
 * how to handle. Unknown keys are silently dropped (intentional — they
 * become a follow-up to add to ConnectorMetadata when discovered).
 */
export function parseConnectorMetadata(raw: unknown): ConnectorMetadata {
  if (!raw || typeof raw !== 'object') return {};
  const m = raw as Record<string, unknown>;
  const out: ConnectorMetadata = {};
  if (typeof m.auth_type === 'string') out.auth_type = m.auth_type;
  if (typeof m.auth_type_label === 'string') out.auth_type_label = m.auth_type_label;
  if (Array.isArray(m.auth_variants)) out.auth_variants = m.auth_variants;
  if (typeof m.setup_guide === 'string') out.setup_guide = m.setup_guide;
  if (typeof m.setup_instructions === 'string') out.setup_instructions = m.setup_instructions;
  if (typeof m.docs_url === 'string') out.docs_url = m.docs_url;
  if (typeof m.summary === 'string') out.summary = m.summary;
  if (typeof m.template_enabled === 'boolean') out.template_enabled = m.template_enabled;
  if (typeof m.pricing_tier === 'string') out.pricing_tier = m.pricing_tier;
  if (typeof m.source === 'string') out.source = m.source;
  if (typeof m.requires_picker === 'string') out.requires_picker = m.requires_picker;
  return out;
}

/**
 * Shared connector shape used by both builtin JSON definitions and
 * Rust-backed ConnectorDefinition.  Single source of truth for the
 * fields every connector must carry.
 */
export interface ConnectorDefinitionBase {
  id: string;
  name: string;
  label: string;
  icon_url?: string | null;
  color: string;
  category: string;
  fields: CredentialTemplateField[];
  healthcheck_config: Record<string, unknown> | null;
  services: { toolName: string; label: string }[];
  events: CredentialTemplateEvent[];
  metadata: Record<string, unknown> | null;
  /** Optional multi-tag list — declared in builtin JSON, not stored on backend. */
  categories?: string[];
  /**
   * Optional 2nd-level resource scoping specs.
   * After credential save + healthcheck, the app can list user-pickable
   * sub-resources (repos, projects, folders) via each spec's list_endpoint
   * and persist the picks to credential.scoped_resources.
   * See docs/resource-scoping-spec.md for the full shape.
   */
  resources?: ResourceSpec[];
}

/**
 * Declarative spec for a 2nd-level sub-resource a credential can be scoped to.
 * Canonical example: GitHub `repositories` (list via /user/repos, pick N).
 */
export interface ResourceSpec {
  /** Stable key used in scoped_resources JSON and requires_resource. */
  id: string;
  /** Short user-facing label (pluralized — "Repositories", "Projects"). */
  label: string;
  /** One-sentence hint shown in the picker. */
  description?: string;
  /** "single" = pick one, "multi" = pick many, "single_or_all" = pick one or broad. */
  selection: 'single' | 'multi' | 'single_or_all';
  /** If true, credential is incomplete until at least one pick is made. */
  required?: boolean;
  /** Other resource ids that must be selected first; their selections are available as template vars. */
  depends_on?: string[];
  list_endpoint: {
    method: 'GET' | 'POST';
    /** URL template — `{{field_key}}` resolves from credential fields, `{{selected.<id>.<prop>}}` from prior picks. */
    url: string;
    headers?: Record<string, string>;
    body?: string;
    /** Pagination strategy. `link_header` = RFC 5988 next rel; `page_param` = numeric page; `cursor` = cursor field. */
    pagination?:
      | { type: 'none' }
      | { type: 'link_header'; max_pages?: number }
      | { type: 'page_param'; page_param: string; per_page?: number; max_pages?: number }
      | { type: 'cursor'; cursor_param: string; cursor_path: string; max_pages?: number };
  };
  response_mapping: {
    /** JSONPath-lite to the array of items. `$` = response root is the array. */
    items_path: string;
    /** Path within an item for its stable id (used as scoped_resources key). */
    id: string;
    /** Path within an item for the picker label. */
    label: string;
    /** Optional secondary line (description, path, url…). */
    sublabel?: string;
    /** Arbitrary extra fields to persist per-pick. Key is our key; value is JSONPath in the item. */
    meta?: Record<string, string>;
  };
  search?: {
    supported: boolean;
    /** `client` = filter in-memory; `server` = refetch with query_template. */
    mode: 'client' | 'server';
    /** Template with `{{query}}` — only used when mode='server'. */
    query_template?: string;
  };
  /** How long to cache the last list response. Default 600s. */
  cache_ttl_seconds?: number;
}

/** Parsed frontend connector definition (JSON fields pre-parsed) */
export interface ConnectorDefinition extends ConnectorDefinitionBase {
  /** Narrowed healthcheck with typed description field. */
  healthcheck_config: { description: string; endpoint?: string; method?: string } | null;
  is_builtin: boolean;
  created_at: string;
  updated_at: string;
}

/** Parse raw connector from Rust binding into frontend ConnectorDefinition */
export function parseConnectorDefinition(raw: RawConnectorDefinition): ConnectorDefinition {
  return {
    id: raw.id,
    name: raw.name,
    label: raw.label,
    icon_url: raw.icon_url,
    color: raw.color,
    category: raw.category,
    fields: safeJsonParse(raw.fields, []),
    healthcheck_config: raw.healthcheck_config ? safeJsonParse(raw.healthcheck_config, null) : null,
    services: safeJsonParse(raw.services, []),
    events: normalizeTemplateEvents(safeJsonParse<unknown>(raw.events, [])),
    metadata: raw.metadata ? safeJsonParse(raw.metadata, null) : null,
    resources: raw.resources ? safeJsonParse(raw.resources, []) : undefined,
    is_builtin: raw.is_builtin,
    created_at: raw.created_at,
    updated_at: raw.updated_at,
  };
}

/**
 * Seed events are authored in two shapes: `{id,name,description}` (what readers
 * key on) and the legacy `{eventType,label}` (local-messaging). Map the legacy
 * shape onto the canonical one so the Events panel never keys a card by
 * undefined; entries with neither an id nor an eventType are dropped.
 */
export function normalizeTemplateEvents(parsed: unknown): CredentialTemplateEvent[] {
  if (!Array.isArray(parsed)) return [];
  const out: CredentialTemplateEvent[] = [];
  for (const raw of parsed) {
    if (!raw || typeof raw !== 'object') continue;
    // Invariant: seed JSON is an untyped object; every field is read through typeof checks below.
    const e = raw as Record<string, unknown>;
    const id = typeof e.id === 'string' ? e.id : typeof e.eventType === 'string' ? e.eventType : null;
    if (!id) continue;
    const name = typeof e.name === 'string' ? e.name : typeof e.label === 'string' ? e.label : id;
    out.push({
      ...(e as Partial<CredentialTemplateEvent>),
      id,
      name,
      description: typeof e.description === 'string' ? e.description : '',
    });
  }
  return out;
}

function safeJsonParse<T>(json: string, fallback: T): T {
  try {
    return JSON.parse(json);
  } catch {
    // intentional: non-critical -- JSON parse fallback
    return fallback;
  }
}

/** Credential template field definition */
export interface CredentialTemplateField {
  key: string;
  label: string;
  type: "text" | "password" | "url" | "select";
  placeholder?: string;
  helpText?: string;
  required?: boolean;
  /**
   * For `type: "select"` fields. Entries can be plain strings (value === label)
   * or `{ value, label }` pairs when the stored value differs from what the
   * user should see — e.g. the Twin connector's `twin_profile_id` field stores
   * a UUID but displays the twin's name.
   */
  options?: Array<string | { value: string; label: string }>;
}

/** Credential template event definition */
export interface CredentialTemplateEvent {
  id: string;
  name: string;
  description: string;
  config_fields?: CredentialTemplateField[];
}

/** An auth method available for a connector (PAT, OAuth, MCP, CLI, etc.) */
export interface ConnectorAuthMethod {
  id: string;
  label: string;
  type: 'credential' | 'mcp' | 'oauth' | 'cli';
  is_default?: boolean;
  /** MCP: npm package name (e.g., "@supabase/mcp-server-supabase") */
  package?: string;
  /** MCP: transport type */
  transport?: 'stdio' | 'sse';
  /** MCP: suggested environment variables */
  suggested_env?: Record<string, string>;
}

/** Extract auth methods from connector metadata, with backward-compatible fallback. */
export function getAuthMethods(connector: ConnectorDefinition): ConnectorAuthMethod[] {
  const meta = (connector.metadata ?? {}) as Record<string, unknown>;
  if (Array.isArray(meta.auth_methods) && meta.auth_methods.length > 0) {
    return meta.auth_methods as ConnectorAuthMethod[];
  }
  const label = typeof meta.auth_type_label === 'string' ? meta.auth_type_label : 'Credential';
  const id = typeof meta.auth_type === 'string' ? meta.auth_type : 'default';
  return [{ id, label, type: 'credential', is_default: true }];
}

// -- Navigation Types ---------------------------------------------------

export type SidebarSection = "home" | "overview" | "teams" | "personas" | "events" | "credentials" | "design-reviews" | "plugins" | "companions" | "studio" | "schedules" | "settings";
/** L2 inside the Teams section: the team workspace (canvas/orchestration) or the Goals hub. */
// `council` left this union on 2026-09-22: the Council page is Curator's, and
// it lives at `companions` -> `curator:council` now.
export type TeamsTab = "workspace" | "goals" | "kpis" | "factory" | "projects" | "lifecycle" | "contest" | "mastermind" | "features" | "whitelist" | "webview";
export type HomeTab = "welcome" | "cockpit" | "roadmap" | "system-check" | "learning";
/** Layout of the single Goals surface: Notes (filmstrip / quest room) or the Ledger table. */
export type GoalsView = "notes" | "ledger";
/** Sub-view within the KPIs hub — surfaced as sidebar sub-items. */
export type KpisTab = "dashboard" | "proposals";
export type EditorTab = "activity" | "matrix" | "use-cases" | "lab" | "settings" | "chat" | "design" | "assertions";
/** Sub-tab within the Design hub — the agent's four standing surfaces, in the
 *  order it is authored: what it IS (`manifest`), what it OWNS
 *  (`responsibilities`), what it REMEMBERS (`brain`), what it REACHES
 *  (`connectors`). `manifest` is the default landing.
 *
 *  Collapsed from ten to four with the agent-manifest rebase (2026-09-04).
 *  `core` became `manifest`; `use-cases` was absorbed by `responsibilities`
 *  (a charter replaces a use case); `prompt` / `parameters` / `triggers` /
 *  `messaging` were read-only recaps of the build wizard; `automations` never
 *  had a tab at all — it was a union member nothing ever rendered. Every
 *  retired value is remapped on rehydrate (`systemStore`), never discarded. */
export type DesignSubTab = "manifest" | "responsibilities" | "brain" | "connectors";
/** Retired DesignSubTab values, kept only for migrating persisted state.
 *  A build that meets one of these in localStorage remaps it rather than
 *  landing the hub on a value no tab answers to. */
export type LegacyDesignSubTab =
  | "use-cases"
  | "prompt"
  | "parameters"
  | "triggers"
  | "messaging"
  | "automations"
  | "core"
  | "design";
/** Legacy EditorTab values kept only for migrating persisted state.
 *  "life" was the top-level living-agent tab, folded into Design sub-tabs. */
export type LegacyEditorTab = "prompt" | "connectors" | "health" | "life";
// "sla" | "health" | "leaderboard" were retired 2026-08-25: those tabs were
// consolidated into Mission Control ("home").
// "extracted" was retired 2026-08-26 (the execution-extracted knowledge graph page).
// "director" was retired 2026-09-22: the Director is the Overseer companion,
// and its reviews page lives at `companions` -> `overseer:reviews`.
export type OverviewTab = "home" | "incidents" | "observability" | "executions" | "manual-review" | "messages" | "events" | "timeline" | "memories" | "memory-graph";
export type TemplateTab = "n8n" | "generated" | "explore" | "recipes" | "presets";
export type CloudTab = "cloud" | "gitlab" | "unified";
/** Every Settings tab id this build knows. The `SettingsTab` union derives
 *  from it, so the rehydrate membership guard (systemStore) and the type
 *  cannot drift apart. */
export const SETTINGS_TABS = ["account", "appearance", "notifications", "radio", "engine", "byom", "portability", "network", "devices", "admin", "api-keys", "history", "limits"] as const;
export type SettingsTab = (typeof SETTINGS_TABS)[number];
/** Approvals' three decision modes — also the deep-link target for handoffs
 *  that want to land the user on a specific Approvals tab. */
export type ApprovalsMode = "reviews" | "backlog";
export type DevToolsTab = "overview" | "llm-overview" | "context-map" | "task-runner" | "fleet" | "workspaces" | "skills";
export type AgentTab = "all" | "create" | "groups" | "cloud";
// `companion` was never a plugin, it was Athena. She is a built-in companion
// now and her pages live at `companions` -> `athena:*` (2026-09-22).
export type PluginTab = "browse" | "dev-tools" | "obsidian-brain" | "drive" | "twin" | "scraper";
export type ObsidianBrainTab = "setup" | "sync" | "browse" | "graph" | "cloud" | "revitalize";
/**
 * The Twin plugin's three tabs. The v2 restructure folded seven into these,
 * and the six retired ids (identity/tone/channels/training/brain/knowledge)
 * are gone from the type along with the pages that used them. A PERSISTED
 * store value can still hold one, so `TwinPage` keeps a runtime redirect
 * table for exactly that — but nothing in the codebase may name one again.
 */
export type TwinTab = "profiles" | "setup" | "hub";
export type EventBusTab = "studio" | "shared" | "live-stream" | "rate-limits" | "test" | "smee-relay" | "cloud-webhooks" | "dead-letter";

// Ollama-as-CLI-engine is deferred — see src/features/settings/sub_engine/libs/engineCapabilities.ts
// and src-tauri/src/engine/ollama.rs (gated behind the `ollama` Cargo feature).
// BYOM-level Ollama (model provider) is unrelated and lives in sub_byom / sub_model_config.
export type CliEngine = "claude_code";

// -- Analytics Types (re-exported from ts-rs bindings) ---------------------

export type { ToolUsageSummary } from "@/lib/bindings/ToolUsageSummary";
export type { ToolUsageOverTime } from "@/lib/bindings/ToolUsageOverTime";
export type { PersonaUsageSummary } from "@/lib/bindings/PersonaUsageSummary";

// -- Persona Info Mixin (shared across enriched types) ------------------

export interface WithPersonaInfo {
  persona_name?: string;
  persona_icon?: string;
  persona_color?: string;
}

// -- Enriched Types (with persona info for global views) ----------------

export interface ManualReviewItem extends WithPersonaInfo {
  id: string;
  persona_id: string;
  /** `null` for a review raised outside any run (the headless App Master's report approval). */
  execution_id: string | null;
  review_type: string;
  content: string;
  severity: string;
  status: string;
  reviewer_notes: string | null;
  context_data: string | null;
  suggested_actions: string | null;
  title: string;
  /**
   * The row's own `description`, carried separately as well as folded into
   * `content`. `ReviewFocusFlow` -- the pending-triage surface -- renders
   * `description` and nothing else below the title, so a shape that dropped it
   * showed the operator a question with no reasoning under it.
   */
  description?: string | null;
  created_at: string;
  resolved_at: string | null;
  /** Where this review originated -- 'local' (default) or 'cloud'. */
  source?: 'local' | 'cloud';
}

export interface GlobalExecution extends PersonaExecution, WithPersonaInfo {}

export interface PersonaReport extends RawPersonaReport, WithPersonaInfo {}
