//! MCP endpoint for browser turns (`POST /browser-bridge/mcp`).
//!
//! JSON-RPC 2.0 subset, cloned from the proven fleet endpoint
//! (`companion/orchestration/mcp`): `initialize`, `notifications/initialized`,
//! `tools/list`, `tools/call`. The CLI discovers it via the per-turn
//! `--mcp-config` written by [`super::build_browser_mcp_config`].
//!
//! **Every `tools/call` goes through the same five gates, in this order**
//! ([`super::policy`]), and the first refusal wins:
//!
//! ```text
//! token -> session -> check_navigation -> (resolve tab) -> check_tool -> charge_budget -> lease -> backend
//! ```
//!
//! **Which origin a call is decided against (2026-12-08).** For a Whitelist
//! session, every call that lands on a page (everything but navigation and
//! the host-level `browser_tabs` / `browser_detach`) is tied to the TAB it
//! lands on first: the backend says which tab that is and where it is now
//! ([`backend::BrowserBackend::resolve_target`]), rules 1-4 run against that
//! live origin, and rule 5 runs on that tab whether or not the call named one.
//! A call that cannot be tied to a tab is refused. The origin the session
//! last navigated to is still checked too, and the stricter of the two
//! answers stands, so a page that redirected itself never buys a call a
//! looser row than the one it was approved under. Page-caused navigations
//! themselves are followed, not blocked (sign-in redirects); the agent just
//! cannot read or act on the page until it is back on a listed origin.
//!
//! Two properties of that line are the whole design. (a) The gate runs in
//! THIS process, before any backend, so the model never chooses the origin,
//! the class or the budget — the approval and the Whitelist row did. (b) A
//! refusal is returned as the JSON of [`super::backend::Refusal`] with
//! `isError: true`, never as a driver's own error string: the closed
//! vocabulary plus a mandatory `hint` is what makes a refusal something the
//! agent can act on alone (agent-actionable-errors).
//!
//! The browser-test lane (`AllowPolicy::Pinned`) keeps its Phase 1 behaviour
//! exactly: its origin was approved when `run_browser_test` was approved, so
//! its writes are not held for a second decision. A Whitelist session's
//! writes are, and in WP1 that hold is a `pending_approval` refusal — WP3
//! wires the approval itself.

use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

use super::backend::{self, Action, Effect, Refusal, RefusalCode, TabTarget, SNAPSHOT_CAP_CHARS};
use super::policy::{self, AllowPolicy, ToolClass};
use super::SessionInfo;

/// Header carrying the per-session token (set in the turn's mcp.json).
pub const SESSION_HEADER: &str = "x-browser-session";

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "personas-browser-bridge";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default per-command relay timeout. Screenshots and waits get more.
const RELAY_TIMEOUT: Duration = Duration::from_secs(30);
const RELAY_TIMEOUT_SLOW: Duration = Duration::from_secs(60);

// ── JSON-RPC plumbing (mirrors orchestration/mcp) ───────────────────────────

#[derive(serde::Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    method: String,
    #[serde(default)]
    params: Value,
    id: Option<Value>,
}

mod codes {
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const UNAUTHORIZED: i32 = -32001;
}

fn rpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub async fn rpc_handler(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    let req: JsonRpcRequest = match serde_json::from_value(body.clone()) {
        Ok(r) => r,
        Err(e) => {
            return Json(rpc_error(
                body.get("id").cloned().unwrap_or(Value::Null),
                codes::INVALID_REQUEST,
                format!("invalid request: {e}"),
            ));
        }
    };
    let Some(id) = req.id else {
        // Notification — no response body.
        return Json(Value::Null);
    };

    match req.method.as_str() {
        "initialize" => Json(rpc_ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
            }),
        )),
        // MCP 2026-07-28: mandatory stateless discovery / dual-era probe.
        // Not session-gated — identity + capabilities only, like `initialize`.
        "server/discover" => Json(rpc_ok(
            id,
            json!({
                "resultType": "complete",
                "supportedVersions": ["2026-07-28", PROTOCOL_VERSION],
                "capabilities": { "tools": {} },
                "instructions": "Personas browser-bridge MCP endpoint. Tool calls require the per-turn X-Browser-Session header.",
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION
                    }
                },
                "ttlMs": 3_600_000,
                "cacheScope": "private"
            }),
        )),
        "tools/list" => Json(rpc_ok(
            id,
            // ttlMs/cacheScope: 2026-07-28 CacheableResult — descriptors are
            // static per build.
            json!({ "tools": tool_descriptors(), "ttlMs": 3_600_000, "cacheScope": "private" }),
        )),
        "tools/call" => {
            let (token, session) = match require_session(&headers) {
                Ok(s) => s,
                Err(msg) => return Json(rpc_error(id, codes::UNAUTHORIZED, msg)),
            };
            match call_tool(&token, &session, req.params).await {
                Ok(result) => Json(rpc_ok(id, result)),
                Err((code, msg)) => Json(rpc_error(id, code, msg)),
            }
        }
        other => Json(rpc_error(
            id,
            codes::METHOD_NOT_FOUND,
            format!("method not found: {other}"),
        )),
    }
}

fn require_session(headers: &HeaderMap) -> Result<(String, SessionInfo), String> {
    let token = headers
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| format!("missing {SESSION_HEADER} header"))?;
    let session = super::session_info(token)
        .ok_or_else(|| "unknown or expired browser session token".to_string())?;
    Ok((token.to_string(), session))
}

// ── Tools ────────────────────────────────────────────────────────────────────

fn tool_descriptors() -> Value {
    let no_args = json!({ "type": "object", "properties": {} });
    let mut tools = legacy_tool_descriptors();
    if let Some(list) = tools.as_array_mut() {
        list.extend(whitelist_tool_descriptors(&no_args));
    }
    tools
}

fn legacy_tool_descriptors() -> Value {
    let no_args = json!({ "type": "object", "properties": {} });
    json!([
        {
            "name": "browser_status",
            "description": "Bridge + backend status: which backend is available (embedded webview, paired Chrome extension, or none), the origins this session may reach, and (when attached) the current tab URL/title. Call this FIRST to confirm the browser is reachable.",
            "inputSchema": no_args
        },
        {
            "name": "browser_navigate",
            "description": "Navigate the current tab to a URL. Only origins this session is allowed to reach are accepted — a whitelisted, enabled origin, or the approved test origin. Everything else is refused with a code and a hint.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Absolute http(s) URL. Omit to open the session's approved target URL." },
                    "tab": { "type": "number", "description": "Tab to act on. Omit for the current tab." }
                }
            }
        },
        {
            "name": "browser_snapshot",
            "description": "Accessibility-tree snapshot of the current page — roles, names, values, element refs. Prefer this over screenshots for inspecting structure and finding elements to interact with. Long snapshots are truncated and say so.",
            "inputSchema": no_args
        },
        {
            "name": "browser_click",
            "description": "Click an element, located by ref, CSS selector, or its visible text (provide at least one).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ref": { "type": "string", "description": "Element ref from the last browser_snapshot." },
                    "selector": { "type": "string", "description": "CSS selector of the element to click." },
                    "text": { "type": "string", "description": "Visible text of the element to click (exact or close match)." },
                    "tab": { "type": "number", "description": "Tab to act on. Omit for the current tab." }
                }
            }
        },
        {
            "name": "browser_type",
            "description": "Type text into an input/textarea located by CSS selector, optionally submitting the enclosing form afterwards.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "selector": { "type": "string", "description": "CSS selector of the input." },
                    "text": { "type": "string", "description": "Text to type." },
                    "submit": { "type": "boolean", "description": "Press Enter / submit the form after typing (default false)." },
                    "tab": { "type": "number", "description": "Tab to act on. Omit for the current tab." }
                },
                "required": ["selector", "text"]
            }
        },
        {
            "name": "browser_screenshot",
            "description": "Screenshot of the visible viewport of the current tab (PNG). Use for visual verification a DOM snapshot can't answer (styling, layout, rendering).",
            "inputSchema": no_args
        },
        {
            "name": "browser_console",
            "description": "Console messages buffered since the tab was attached (errors, warnings, logs) plus failed network requests when available.",
            "inputSchema": no_args
        },
        {
            "name": "browser_wait_for",
            "description": "Wait until the page contains the given visible text, or until the timeout elapses.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Visible text to wait for." },
                    "timeout_ms": { "type": "number", "description": "Max wait in milliseconds (default 5000, cap 30000)." }
                },
                "required": ["text"]
            }
        },
        {
            "name": "browser_detach",
            "description": "Release the tab (detach the debugger, stop console capture). Call when the work is done.",
            "inputSchema": no_args
        }
    ])
}

fn whitelist_tool_descriptors(no_args: &Value) -> Vec<Value> {
    vec![
        json!({
            "name": "browser_tabs",
            "description": "List the open tabs: id, url, title, origin, which is focused, and which principal holds each tab's lease. Call this before acting on a tab you did not open.",
            "inputSchema": no_args
        }),
        json!({
            "name": "browser_select",
            "description": "Choose an option in a <select>, located by ref or CSS selector.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ref": { "type": "string", "description": "Element ref from the last browser_snapshot." },
                    "selector": { "type": "string", "description": "CSS selector of the select element." },
                    "value": { "type": "string", "description": "Option value (or visible label) to choose." },
                    "tab": { "type": "number" }
                },
                "required": ["value"]
            }
        }),
        json!({
            "name": "browser_submit",
            "description": "Submit a form, located by ref or CSS selector. A write: it goes to the operator unless the page's own manifest proves it reversible and internal.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ref": { "type": "string" },
                    "selector": { "type": "string", "description": "CSS selector of the form." },
                    "tab": { "type": "number" }
                }
            }
        }),
        json!({
            "name": "browser_page_tools",
            "description": "List the tools the current page declares for itself (WebMCP native or polyfill), with each tool's declared reversibility and side effects. A page that declares none reads as zero tools — use the generic hands instead. What a page declares here does not decide whether a call runs unasked; see browser_call_page_tool.",
            "inputSchema": no_args
        }),
        json!({
            "name": "browser_call_page_tool",
            "description": "Call one of the tools browser_page_tools listed, by name, with its arguments. Whether it runs unasked is decided by Personas, not by you: only a tool the site's operator-confirmed scan recorded as reversible with non-external side effects runs, and only when you echo those two flags; any other tool, and any call without them, goes to the operator.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Tool name exactly as browser_page_tools reported it." },
                    "arguments": { "type": "object", "description": "Arguments object for that tool." },
                    "reversible": { "type": "boolean", "description": "The tool's `reversible` flag as browser_page_tools reported it. It can only make the call stricter." },
                    "side_effects": { "type": "string", "description": "The tool's `side_effects` (none | internal | external) as browser_page_tools reported it. It can only make the call stricter." },
                    "tab": { "type": "number" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "browser_login",
            "description": "Log in to the current origin using the credential the operator bound to it in Browser > Whitelist. Personas fills the fields — you never see and never need the values. Always goes to the operator for a decision.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": { "type": "number" }
                }
            }
        }),
        json!({
            "name": "browser_request_site",
            "description": "Ask the operator to add an origin to the Whitelist, with a one-line reason. This is how you unblock yourself THROUGH the operator after an origin_not_allowed refusal — file it once and continue with other work; do not resend it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "origin": { "type": "string", "description": "scheme://host[:port] you need." },
                    "reason": { "type": "string", "description": "One line: what you need it for." }
                },
                "required": ["origin", "reason"]
            }
        }),
    ]
}

fn text_result(text: impl Into<String>) -> Value {
    json!({ "content": [ { "type": "text", "text": text.into() } ], "isError": false })
}

fn error_result(text: impl Into<String>) -> Value {
    json!({ "content": [ { "type": "text", "text": text.into() } ], "isError": true })
}

/// A refusal, as the agent receives it: the closed vocabulary plus its hint,
/// serialised as JSON. Never a driver string — see the module note.
fn refusal_result(refusal: Refusal) -> Value {
    let body = serde_json::to_string(&refusal).unwrap_or_else(|_| {
        // Refusal is a plain struct of owned strings, so this is unreachable;
        // degrading to the code itself still leaves the agent something
        // actionable, which is the property that matters.
        format!("{{\"reason\":\"{:?}\"}}", refusal.reason)
    });
    error_result(body)
}

/// Honest truncation: a read that does not fit says how much it is showing.
fn cap_text(text: String) -> String {
    if text.chars().count() <= SNAPSHOT_CAP_CHARS {
        return text;
    }
    let total = text.chars().count();
    let head: String = text.chars().take(SNAPSHOT_CAP_CHARS).collect();
    format!("{head}\n\n(showing {SNAPSHOT_CAP_CHARS} of {total})")
}

// ── The gate ─────────────────────────────────────────────────────────────────

/// Build the action vocabulary entry for a tool name. `None` = not a tool
/// this bridge serves.
fn action_for(name: &str, args: &Value) -> Option<Action> {
    let a = args.clone();
    Some(match name {
        "browser_status" => Action::Status,
        "browser_navigate" => Action::Navigate(a),
        "browser_snapshot" => Action::Snapshot(a),
        "browser_click" => Action::Click(a),
        "browser_type" => Action::Type(a),
        "browser_select" => Action::Select(a),
        "browser_submit" => Action::Submit(a),
        "browser_screenshot" => Action::Screenshot(a),
        "browser_console" => Action::Console(a),
        "browser_wait_for" => Action::WaitFor(a),
        "browser_tabs" => Action::Tabs,
        "browser_page_tools" => Action::PageTools(a),
        "browser_call_page_tool" => Action::CallPageTool(a),
        "browser_login" => Action::Login(a),
        "browser_detach" => Action::Detach,
        _ => return None,
    })
}

fn tab_arg(args: &Value) -> Option<u32> {
    args.get("tab")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
}

/// Which origin this call is decided against.
///
/// Navigation names its own; everything else acts on where the session
/// already is. A Whitelist session that has not navigated has no origin to
/// decide against, and saying so (with the next command in the hint) is the
/// honest answer — guessing one would be the gate choosing a target for the
/// model.
fn call_origin(session: &SessionInfo, name: &str, args: &Value) -> Result<String, Refusal> {
    if name == "browser_navigate" {
        let url = match args.get("url").and_then(|v| v.as_str()) {
            Some(u) if !u.trim().is_empty() => u.trim().to_string(),
            _ => session.target_url.clone(),
        };
        return super::origin_of(&url).map_err(|e| {
            Refusal::new(RefusalCode::ValidatorFailed)
                .with_hint(format!("{e}; pass an absolute http(s) URL"))
        });
    }
    if let Some(origin) = session.current_origin.clone() {
        return Ok(origin);
    }
    match &session.allow {
        AllowPolicy::Pinned(origin) => Ok(origin.clone()),
        AllowPolicy::Whitelist => Err(Refusal::new(RefusalCode::OriginNotAllowed).with_hint(
            "this session has not opened a page yet; call browser_navigate with a whitelisted origin first",
        )),
    }
}

/// What the gate decided for one call.
#[derive(Debug)]
struct Verdict {
    /// The origin the call is reported under: the tab's live origin when the
    /// call was tied to a tab, else the session's.
    origin: String,
    class: ToolClass,
    /// The tab the gate judged. The backend is handed THIS id, so focus
    /// moving between the gate and the act cannot retarget the call.
    tab: Option<u32>,
}

/// Does this call act on a page (and so on a tab)? Navigation names its own
/// target, and `browser_tabs` / `browser_detach` address the host, not a page.
fn lands_on_a_page(name: &str, action: &Action) -> bool {
    name != "browser_navigate" && action.effect() != Effect::Meta
}

/// The live origin of the tab a call landed on. A tab on no web origin
/// (`about:blank`, `data:`, an error page) is not a listed origin.
fn live_origin(target: &TabTarget) -> Result<String, Refusal> {
    super::origin_of(&target.url).map_err(|_| {
        Refusal::new(RefusalCode::OriginNotAllowed).with_hint(format!(
            "tab {} is not on a web origin; call browser_navigate with a whitelisted origin",
            target.id
        ))
    })
}

/// Run rules 1-5 for one call and return what stands.
///
/// `resolve` asks the backend the call will go to which tab a `tab` argument
/// (or its absence) lands on; see the module note for when it is used.
fn gate(
    token: &str,
    session: &SessionInfo,
    name: &str,
    args: &Value,
    action: &Action,
    resolve: &dyn Fn(Option<u32>) -> Result<TabTarget, Refusal>,
) -> Result<Verdict, Refusal> {
    let remembered = call_origin(session, name, args)?;
    let whitelist = matches!(session.allow, AllowPolicy::Whitelist);
    let named = tab_arg(args);

    // Rules 1-2 (navigation only; check_tool re-checks them for the rest).
    if name == "browser_navigate" {
        policy::check_navigation(&session.allow, &remembered, &session.principal)?;
    }

    // Tie a Whitelist page call to its tab. No tab, no call.
    let target = if whitelist && lands_on_a_page(name, action) {
        Some(resolve(named)?)
    } else {
        None
    };
    let live = target.as_ref().map(live_origin).transpose()?;
    // The remembered origin is decided too when the page has moved off it:
    // the stricter answer stands, so a redirect can only ever tighten.
    let also_remembered = live.as_deref() != Some(remembered.as_str());

    // Rule 3. The live origin first, so its refusal is the one reported. A
    // page tool's class comes from the row of the origin it is judged under
    // (`policy::page_tool_class`), never from the caller's say-so alone.
    let derived = |origin: &str| match name {
        "browser_call_page_tool" => Some(policy::page_tool_class(origin, args)),
        _ => None,
    };
    let mut class: Option<ToolClass> = None;
    if let Some(live) = &live {
        class = Some(policy::check_tool(
            &session.allow,
            live,
            name,
            action.effect(),
            derived(live),
        )?);
    }
    if also_remembered {
        let c = policy::check_tool(
            &session.allow,
            &remembered,
            name,
            action.effect(),
            derived(&remembered),
        )?;
        class = Some(class.map_or(c, |prev| policy::strictest(prev, c)));
    }
    // INVARIANT: at least one of the two branches above ran — when `live` is
    // `None`, `also_remembered` is true.
    let class = class.unwrap_or(ToolClass::Gated);

    // Rule 4. Charged to the row governing the page the call lands on (and to
    // the remembered one as well when they differ).
    if let Some(live) = &live {
        policy::charge_budget(token, live)?;
    }
    if also_remembered {
        policy::charge_budget(token, &remembered)?;
    }

    // Rule 5, on the tab the call will really land on, named or not. A
    // Whitelist navigation with no `tab` lands on the backend's current tab,
    // which the backend's own navigate re-checks too; checking it here keeps
    // rule 5 at the gate for every call, as the module note promises.
    let lease_tab = match &target {
        Some(t) => Some(t.id),
        None if whitelist && name == "browser_navigate" => {
            resolve(named).ok().map(|t| t.id).or(named)
        }
        None => named,
    };
    if let Some(tab) = lease_tab {
        policy::check_lease(tab, &session.principal)?;
    }

    if name == "browser_navigate" {
        super::set_session_origin(token, &remembered);
    }
    Ok(Verdict {
        origin: live.unwrap_or(remembered),
        class,
        tab: target.map(|t| t.id),
    })
}

/// Does a `GATED` class stop this call in WP1?
///
/// For a Whitelist session, yes: the approval it needs is the operator's and
/// WP3 builds it, so the honest answer today is `pending_approval` with a
/// hint that says not to resend. For the browser-test lane the decision
/// already happened — the operator approved `run_browser_test` for this
/// origin — so its writes run, exactly as they did in Phase 1.
fn approval_hold(session: &SessionInfo, class: ToolClass, name: &str) -> Option<Refusal> {
    if class != ToolClass::Gated || matches!(session.allow, AllowPolicy::Pinned(_)) {
        return None;
    }
    Some(
        Refusal::new(RefusalCode::PendingApproval).with_hint(format!(
            "`{name}` is a gated write; it is filed for the operator's decision on the orb. Do not resend it — continue with reads or other work."
        )),
    )
}

// ── Dispatch ─────────────────────────────────────────────────────────────────

async fn call_tool(
    token: &str,
    session: &SessionInfo,
    params: Value,
) -> Result<Value, (i32, String)> {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or((codes::INVALID_PARAMS, "missing tool name".to_string()))?
        .to_string();
    let mut args = params.get("arguments").cloned().unwrap_or(json!({}));

    // `browser_status` answers even with no backend — that's its job, and it
    // is the tool the hint of every NoBackend refusal points at.
    if name == "browser_status" {
        return Ok(status_result(session).await);
    }

    // A write that only the operator can authorise. WP3 files the approval;
    // WP1 answers honestly that it is not wired rather than pretending.
    if name == "browser_request_site" || name == "browser_login" {
        return Ok(refusal_result(pending_write_refusal(&name, &args)));
    }

    let Some(action) = action_for(&name, &args) else {
        return Err((codes::METHOD_NOT_FOUND, format!("unknown tool `{name}`")));
    };

    if name == "browser_click"
        && args.get("selector").and_then(|v| v.as_str()).is_none()
        && args.get("text").and_then(|v| v.as_str()).is_none()
        && args.get("ref").and_then(|v| v.as_str()).is_none()
    {
        return Err((
            codes::INVALID_PARAMS,
            "browser_click needs `ref`, `selector` or `text`".to_string(),
        ));
    }

    // ONE backend for the whole call: the one the gate asks which tab the
    // call lands on is the one the call goes to.
    let chosen = backend::preferred_backend();
    let resolve = |tab: Option<u32>| match &chosen {
        Some(b) => b.resolve_target(tab),
        None => Err(Refusal::new(RefusalCode::NoBackend)),
    };
    let verdict = match gate(token, session, &name, &args, &action, &resolve) {
        Ok(v) => v,
        Err(refusal) => return Ok(refusal_result(refusal)),
    };
    if let Some(hold) = approval_hold(session, verdict.class, &name) {
        return Ok(refusal_result(hold.with_origin(verdict.origin)));
    }

    // Navigation is normalised to the URL the gate actually approved, so the
    // backend cannot be handed something the gate did not read.
    if name == "browser_navigate" {
        let url = match args.get("url").and_then(|v| v.as_str()) {
            Some(u) if !u.trim().is_empty() => u.trim().to_string(),
            _ => session.target_url.clone(),
        };
        args = json!({ "url": url });
    }

    // WHO is acting travels with the action. The gate above ran rules 1-5 for
    // the call it can see; the backend re-runs rules 1 and 5 for the
    // navigation it issues itself (`tabs::navigate`) against this, never
    // against a principal of its own choosing. A navigation the PAGE causes
    // (a redirect, a followed link, a page rewriting its own location) is
    // followed, not gated: the gate's live-origin read on the NEXT call is
    // what keeps an agent off a page that walked itself off the list.
    let ctx = backend::CallContext {
        principal: session.principal.clone(),
        policy: session.allow.clone(),
    };
    let tab = verdict.tab.or_else(|| tab_arg(&args));
    dispatch(&name, args, action, &ctx, chosen, tab).await
}

/// Send the action to whichever backend can take it.
///
/// Order: the registered backend `call_tool` chose (the embedded webview,
/// then the extension — `backend::preferred_backend`), then the Phase 1 relay
/// for the tools the paired extension already implements, then `NoBackend`.
/// A Whitelist page call never reaches the relay: the gate refused it already
/// when no registered backend could name its tab.
async fn dispatch(
    name: &str,
    args: Value,
    action: Action,
    ctx: &backend::CallContext,
    chosen: Option<Arc<dyn backend::BrowserBackend>>,
    tab: Option<u32>,
) -> Result<Value, (i32, String)> {
    if let Some(b) = chosen {
        return Ok(match b.call(tab, action, ctx).await {
            Ok(outcome) => outcome_result(name, outcome.output),
            Err(refusal) => refusal_result(refusal),
        });
    }

    if !super::extension_connected() || !RELAY_TOOLS.contains(&name) {
        return Ok(refusal_result(Refusal::new(RefusalCode::NoBackend)));
    }

    let result = relay_or_tool_error(name, args.clone(), relay_timeout(name, &args)).await;

    // Screenshots come back as an MCP image block so the model can SEE them.
    if name == "browser_screenshot" {
        if let Some(data) = result
            .get("__relay_ok")
            .and_then(|r| r.get("data"))
            .and_then(|v| v.as_str())
        {
            let mime = result
                .get("__relay_ok")
                .and_then(|r| r.get("mimeType"))
                .and_then(|v| v.as_str())
                .unwrap_or("image/png");
            return Ok(json!({
                "content": [ { "type": "image", "data": data, "mimeType": mime } ],
                "isError": false
            }));
        }
    }

    Ok(unwrap_relay(result))
}

/// The tools the paired Chrome extension implements. The Whitelist vocabulary
/// (tabs, select, submit, page tools) reaches it only once a backend is
/// registered for it — routing a name the extension does not know would
/// produce a driver error string, which is exactly what the refusal
/// vocabulary exists to prevent.
const RELAY_TOOLS: [&str; 8] = [
    "browser_navigate",
    "browser_snapshot",
    "browser_click",
    "browser_type",
    "browser_screenshot",
    "browser_console",
    "browser_wait_for",
    "browser_detach",
];

fn relay_timeout(name: &str, args: &Value) -> Duration {
    match name {
        "browser_screenshot" | "browser_snapshot" => RELAY_TIMEOUT_SLOW,
        "browser_wait_for" => {
            let ms = args
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(5000)
                .min(30_000);
            Duration::from_millis(ms) + Duration::from_secs(10)
        }
        _ => RELAY_TIMEOUT,
    }
}

fn outcome_result(name: &str, output: Value) -> Value {
    if name == "browser_screenshot" {
        if let Some(data) = output.get("data").and_then(|v| v.as_str()) {
            let mime = output
                .get("mimeType")
                .and_then(|v| v.as_str())
                .unwrap_or("image/png");
            return json!({
                "content": [ { "type": "image", "data": data, "mimeType": mime } ],
                "isError": false
            });
        }
    }
    let text = match output {
        Value::String(s) => s,
        other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string()),
    };
    text_result(cap_text(text))
}

fn pending_write_refusal(name: &str, args: &Value) -> Refusal {
    let refusal = Refusal::new(RefusalCode::PendingApproval);
    if name == "browser_request_site" {
        let origin = args
            .get("origin")
            .and_then(|v| v.as_str())
            .unwrap_or("that origin");
        return refusal.with_origin(origin).with_hint(format!(
            "the request for {origin} is the operator's to decide, on the orb or under Browser > Whitelist. Do not resend it — continue with other work."
        ));
    }
    refusal.with_hint(
        "browser_login is executed by Personas with the credential the operator bound to this origin, after their decision. Do not resend it, and never ask the user for the values.",
    )
}

/// Status answers with the policy context the agent needs to plan, whether or
/// not a backend is up.
async fn status_result(session: &SessionInfo) -> Value {
    let backend_kind = backend::preferred_backend().map(|b| b.kind());
    let reach = match &session.allow {
        AllowPolicy::Pinned(origin) => json!({ "mode": "pinned", "origin": origin }),
        AllowPolicy::Whitelist => json!({ "mode": "whitelist" }),
    };

    if backend_kind.is_none() && !super::extension_connected() {
        let mut refusal = Refusal::new(RefusalCode::NoBackend);
        if let AllowPolicy::Pinned(origin) = &session.allow {
            refusal = refusal.with_origin(origin);
        }
        return refusal_result(refusal);
    }

    let mut merged = json!({
        "connected": true,
        "backend": backend_kind.map(|k| serde_json::to_value(k).unwrap_or(Value::Null)),
        "principal": session.principal.as_wire(),
        "reach": reach,
        "current_origin": session.current_origin,
    });

    if backend_kind.is_none() {
        let envelope = relay_or_tool_error("browser_status", json!({}), RELAY_TIMEOUT).await;
        if let (Some(obj), Some(ext)) = (
            merged.as_object_mut(),
            envelope.get("__relay_ok").and_then(|v| v.as_object()),
        ) {
            for (k, v) in ext {
                obj.entry(k.clone()).or_insert(v.clone());
            }
        }
    }
    text_result(serde_json::to_string_pretty(&merged).unwrap_or_default())
}

/// Relay a frame; encode success as `{"__relay_ok": <result>}` and failure as
/// `{"__relay_err": "<msg>"}` so callers can post-process before flattening.
async fn relay_or_tool_error(method: &str, args: Value, timeout: Duration) -> Value {
    match super::relay::send_command(method, args, timeout).await {
        Ok(result) => json!({ "__relay_ok": result }),
        Err(e) => json!({ "__relay_err": e }),
    }
}

/// Flatten a relay envelope into the MCP text/error content shape. A relay
/// failure is normalised to the `timeout` code rather than surfaced as the
/// driver's own text (agent-actionable-errors).
fn unwrap_relay(envelope: Value) -> Value {
    if let Some(err) = envelope.get("__relay_err").and_then(|v| v.as_str()) {
        tracing::debug!(error = %err, "browser bridge: relay command failed");
        return refusal_result(Refusal::new(RefusalCode::Timeout));
    }
    let payload = envelope.get("__relay_ok").cloned().unwrap_or(Value::Null);
    let text = match payload {
        Value::String(s) => s,
        other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string()),
    };
    text_result(cap_text(text))
}

#[cfg(test)]
mod tests {
    use super::super::backend::{Effect, Principal};
    use super::*;

    fn whitelist_session(current: Option<&str>) -> SessionInfo {
        SessionInfo {
            principal: Principal::Operator,
            allow: AllowPolicy::Whitelist,
            target_url: String::new(),
            current_origin: current.map(|s| s.to_string()),
        }
    }

    fn pinned_session() -> SessionInfo {
        SessionInfo {
            principal: Principal::Athena,
            allow: AllowPolicy::Pinned("http://localhost:8765".into()),
            target_url: "http://localhost:8765/app".into(),
            current_origin: None,
        }
    }

    #[test]
    fn every_descriptor_is_a_tool_the_bridge_can_route() {
        let tools = tool_descriptors();
        let names: Vec<String> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        for expected in [
            "browser_tabs",
            "browser_select",
            "browser_submit",
            "browser_page_tools",
            "browser_call_page_tool",
            "browser_login",
            "browser_request_site",
        ] {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }
        for name in &names {
            // The two operator-decided writes are answered before dispatch.
            if name == "browser_request_site" {
                continue;
            }
            assert!(
                action_for(name, &json!({})).is_some(),
                "{name} has a descriptor but no action"
            );
        }
        // Every descriptor carries a description an agent can act on.
        for t in tools.as_array().unwrap() {
            assert!(t["description"].as_str().unwrap().len() > 40);
        }
    }

    #[test]
    fn a_refusal_is_json_never_a_driver_string() {
        let result = refusal_result(
            Refusal::new(RefusalCode::OriginNotAllowed).with_origin("https://evil.example"),
        );
        assert_eq!(result["isError"], true);
        let body: Refusal =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body.reason, RefusalCode::OriginNotAllowed);
        assert_eq!(body.origin.as_deref(), Some("https://evil.example"));
        assert!(
            !body.hint.is_empty(),
            "a refusal always names the next step"
        );
    }

    #[test]
    fn a_relay_failure_is_normalised_to_the_closed_vocabulary() {
        let out = unwrap_relay(json!({ "__relay_err": "chrome.debugger: Cannot attach" }));
        assert_eq!(out["isError"], true);
        let text = out["content"][0]["text"].as_str().unwrap();
        assert!(
            !text.contains("chrome.debugger"),
            "the driver's own text must never reach the model: {text}"
        );
        let body: Refusal = serde_json::from_str(text).unwrap();
        assert_eq!(body.reason, RefusalCode::Timeout);
    }

    #[test]
    fn reads_are_capped_and_say_so() {
        let short = "x".repeat(10);
        assert_eq!(cap_text(short.clone()), short);
        let long = "y".repeat(SNAPSHOT_CAP_CHARS + 500);
        let capped = cap_text(long);
        assert!(capped.contains(&format!(
            "(showing {SNAPSHOT_CAP_CHARS} of {})",
            SNAPSHOT_CAP_CHARS + 500
        )));
    }

    #[test]
    fn a_whitelist_session_that_has_not_navigated_is_told_what_to_call() {
        let err =
            call_origin(&whitelist_session(None), "browser_snapshot", &json!({})).unwrap_err();
        assert_eq!(err.reason, RefusalCode::OriginNotAllowed);
        assert!(err.hint.contains("browser_navigate"));

        assert_eq!(
            call_origin(
                &whitelist_session(Some("https://app.example")),
                "browser_snapshot",
                &json!({})
            )
            .unwrap(),
            "https://app.example"
        );
        // The pinned lane never needs one — its origin IS the session.
        assert_eq!(
            call_origin(&pinned_session(), "browser_snapshot", &json!({})).unwrap(),
            "http://localhost:8765"
        );
        // Navigation names its own, and a non-URL is a validator failure.
        assert_eq!(
            call_origin(
                &pinned_session(),
                "browser_navigate",
                &json!({ "url": "http://localhost:8765/x" })
            )
            .unwrap(),
            "http://localhost:8765"
        );
        assert_eq!(
            call_origin(
                &pinned_session(),
                "browser_navigate",
                &json!({ "url": "file:///etc/passwd" })
            )
            .unwrap_err()
            .reason,
            RefusalCode::ValidatorFailed
        );
    }

    /// REGRESSION: the browser-test lane's writes were approved when the run
    /// was approved. Holding them again would break `run_browser_test`.
    #[test]
    fn only_a_whitelist_session_holds_a_gated_write() {
        assert!(approval_hold(&pinned_session(), ToolClass::Gated, "browser_click").is_none());
        let held = approval_hold(&whitelist_session(None), ToolClass::Gated, "browser_click")
            .expect("a whitelist write is held");
        assert_eq!(held.reason, RefusalCode::PendingApproval);
        assert!(held.hint.contains("Do not resend"));
        assert!(approval_hold(
            &whitelist_session(None),
            ToolClass::Read,
            "browser_snapshot"
        )
        .is_none());
        assert!(
            approval_hold(&whitelist_session(None), ToolClass::Auto, "browser_click").is_none()
        );
    }

    /// F6 at the gate: a caller describing a page tool as harmless no longer
    /// makes it run unasked. The page tool list of the scan the operator
    /// confirmed decides; the caller's flags can only tighten.
    #[test]
    fn a_page_tool_the_confirmed_scan_does_not_prove_is_held_whatever_the_caller_says() {
        let (_guard, pool) = policy::installed_pool_for_tests();
        let site = "https://f6-gate.example";
        seed(&pool, site, true, None);
        let report = personas_core::models::BrowserSiteScan {
            page_tools: vec![
                personas_core::models::BrowserPageTool {
                    name: "add_note".into(),
                    description: String::new(),
                    reversible: true,
                    side_effects: personas_core::models::BrowserSideEffects::Internal,
                    class: ToolClass::Auto,
                },
                personas_core::models::BrowserPageTool {
                    name: "send_invoice".into(),
                    description: String::new(),
                    reversible: false,
                    side_effects: personas_core::models::BrowserSideEffects::External,
                    class: ToolClass::Gated,
                },
            ],
            tier: 2,
            ..Default::default()
        };
        let report = serde_json::to_string(&report).unwrap();
        sites_repo::set_scan(
            &pool,
            site,
            personas_core::models::BrowserScanStatus::Confirmed,
            Some(2),
            Some(&report),
            None,
        )
        .unwrap();

        let (token, session) = wl("f6-gate", site);
        let call = action_for("browser_call_page_tool", &json!({})).unwrap();
        let asked = std::cell::Cell::new(None);
        let tab = on(91_131, "https://f6-gate.example/app", &asked);
        let class_of = |args: Value| {
            gate(
                &token,
                &session,
                "browser_call_page_tool",
                &args,
                &call,
                &tab,
            )
            .unwrap()
            .class
        };
        let harmless =
            |name: &str| json!({ "name": name, "reversible": true, "side_effects": "internal" });

        // THE DEFECT: before the fix each of these was `auto` and ran unasked.
        let v = class_of(harmless("send_invoice"));
        assert_eq!(v, ToolClass::Gated, "the page recorded it irreversible");
        let held = approval_hold(&session, v, "browser_call_page_tool")
            .expect("a gated page tool is held");
        assert_eq!(held.reason, RefusalCode::PendingApproval);
        assert_eq!(
            class_of(harmless("not_on_the_page")),
            ToolClass::Gated,
            "a tool the confirmed scan never saw"
        );

        // A tool the confirmed scan recorded reversible + internal still runs.
        assert_eq!(class_of(harmless("add_note")), ToolClass::Auto);
        assert!(approval_hold(&session, ToolClass::Auto, "browser_call_page_tool").is_none());

        // The caller's flags only tighten.
        assert_eq!(
            class_of(json!({ "name": "add_note", "reversible": false })),
            ToolClass::Gated
        );
        assert_eq!(
            class_of(json!({ "name": "add_note" })),
            ToolClass::Gated,
            "silence from the caller stays gated, as before"
        );

        // An ask-first override the operator set on the PAGE tool's name holds
        // (before the fix the gate only ever looked the override up under
        // `browser_call_page_tool`, so this one was never applied).
        sites_repo::set_override(&pool, site, "add_note", Some(ToolClass::Gated)).unwrap();
        assert_eq!(class_of(harmless("add_note")), ToolClass::Gated);
        sites_repo::set_override(&pool, site, "add_note", None).unwrap();
    }

    #[test]
    fn the_write_pair_answers_with_pending_approval_and_a_do_not_resend_hint() {
        let r = pending_write_refusal(
            "browser_request_site",
            &json!({ "origin": "https://new.example", "reason": "invoices" }),
        );
        assert_eq!(r.reason, RefusalCode::PendingApproval);
        assert_eq!(r.origin.as_deref(), Some("https://new.example"));
        assert!(r.hint.contains("Do not resend"));

        let r = pending_write_refusal("browser_login", &json!({}));
        assert_eq!(r.reason, RefusalCode::PendingApproval);
        assert!(r.hint.contains("never ask the user"));
    }

    // ── F5: the gate judges the tab, not the session ─────────────────────────

    use crate::db::repos::browser::sites as sites_repo;
    use personas_core::models::UpsertBrowserSiteInput;

    fn seed(pool: &crate::db::DbPool, origin: &str, enabled: bool, budget: Option<i32>) {
        sites_repo::upsert(
            pool,
            UpsertBrowserSiteInput {
                origin: origin.into(),
                enabled: Some(enabled),
                budget,
                ..Default::default()
            },
        )
        .expect("seed row");
    }

    /// A resolver standing in for the webview: every call lands on `id` at
    /// `url`, and the `tab` it was asked about is recorded.
    fn on<'a>(
        id: u32,
        url: &'static str,
        asked: &'a std::cell::Cell<Option<Option<u32>>>,
    ) -> impl Fn(Option<u32>) -> Result<TabTarget, Refusal> + 'a {
        move |tab| {
            asked.set(Some(tab));
            Ok(TabTarget {
                id,
                url: url.to_string(),
            })
        }
    }

    fn wl(principal: &str, remembered: &str) -> (String, SessionInfo) {
        let p = Principal::Session(principal.into());
        let token = super::super::register_session(p.clone(), AllowPolicy::Whitelist);
        let session = SessionInfo {
            principal: p,
            allow: AllowPolicy::Whitelist,
            target_url: String::new(),
            current_origin: Some(remembered.to_string()),
        };
        (token, session)
    }

    const LISTED: &str = "https://f5-listed.example";
    const OTHER: &str = "https://f5-other.example";
    const PAUSED: &str = "https://f5-paused.example";
    const TIGHT: &str = "https://f5-tight.example";

    fn seed_f5(pool: &crate::db::DbPool) {
        seed(pool, LISTED, true, None);
        seed(pool, OTHER, true, None);
        seed(pool, PAUSED, false, None);
        seed(pool, TIGHT, true, Some(1));
    }

    /// Rows 1-6 of the F5 table: a Whitelist page call is decided against
    /// where the tab IS, and a call no tab can be found for is refused.
    #[test]
    fn a_whitelist_page_call_is_decided_against_the_tabs_live_origin() {
        let (_guard, pool) = policy::installed_pool_for_tests();
        seed_f5(&pool);
        let (token, session) = wl("f5-live", LISTED);
        let snap = action_for("browser_snapshot", &json!({})).unwrap();
        let asked = std::cell::Cell::new(None);

        // Live == remembered, listed: allowed, on the resolved tab.
        let v = gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &on(91_101, "https://f5-listed.example/inbox", &asked),
        )
        .unwrap();
        assert_eq!(v.origin, LISTED);
        assert_eq!(v.tab, Some(91_101));
        assert_eq!(v.class, ToolClass::Read);
        assert_eq!(
            asked.get(),
            Some(None),
            "no tab named: the backend's current tab"
        );

        // A named tab is what the backend is asked about.
        gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({ "tab": 91_102 }),
            &snap,
            &on(91_102, "https://f5-listed.example/", &asked),
        )
        .unwrap();
        assert_eq!(asked.get(), Some(Some(91_102)));

        // THE DEFECT: remembered origin listed, the tab walked off the list.
        // Before the fix this passed, judged against LISTED.
        let err = gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &on(91_103, "https://f5-unlisted.example/phish", &asked),
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::OriginNotAllowed);
        assert_eq!(err.origin.as_deref(), Some("https://f5-unlisted.example"));

        // The tab is on a paused origin.
        let err = gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &on(91_104, "https://f5-paused.example/x", &asked),
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::OriginDisabled);
        assert_eq!(err.origin.as_deref(), Some(PAUSED));

        // The tab is on no web origin at all.
        let err = gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &on(91_105, "about:blank", &asked),
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::OriginNotAllowed);

        // No backend can say which tab the call lands on: refused, not waved
        // through (before the fix: allowed, then sent wherever).
        let err = gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &|_| Err(Refusal::new(RefusalCode::NoBackend)),
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::NoBackend);

        // A write lands the same way: an `auto` page tool on an unlisted tab
        // is refused, not run.
        let call = action_for("browser_call_page_tool", &json!({})).unwrap();
        let err = gate(
            &token,
            &session,
            "browser_call_page_tool",
            &json!({ "name": "x", "reversible": true, "side_effects": "internal" }),
            &call,
            &on(91_106, "https://f5-unlisted.example/", &asked),
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::OriginNotAllowed);

        // Unchanged: a Whitelist session that never navigated is still told to.
        let fresh = SessionInfo {
            current_origin: None,
            ..wl("f5-fresh", LISTED).1
        };
        let err = gate(
            &token,
            &fresh,
            "browser_snapshot",
            &json!({}),
            &snap,
            &on(91_107, "https://f5-listed.example/", &asked),
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::OriginNotAllowed);
        assert!(err.hint.contains("browser_navigate"));
    }

    /// Rows 7-8: when the page moved from one listed row to another, the
    /// stricter of the two stands and the budget is the live row's.
    #[test]
    fn a_moved_page_is_held_to_the_stricter_row_and_charged_to_the_live_one() {
        let (_guard, pool) = policy::installed_pool_for_tests();
        seed_f5(&pool);
        let snap = action_for("browser_snapshot", &json!({})).unwrap();
        let asked = std::cell::Cell::new(None);

        // Budget: the live row allows 1 call per turn; the remembered row 50.
        // Before the fix both calls were charged to LISTED and both passed.
        let (token, session) = wl("f5-budget", LISTED);
        let tight = on(91_111, "https://f5-tight.example/", &asked);
        assert!(gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &tight
        )
        .is_ok());
        let err = gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &tight,
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::BudgetExhausted);
        assert_eq!(err.origin.as_deref(), Some(TIGHT));

        // The remembered row is still decided: it was paused since the
        // navigation, the live one is listed -> refused (as before the fix).
        let (token, session) = wl("f5-remembered-paused", PAUSED);
        let err = gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &on(91_112, "https://f5-other.example/", &asked),
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::OriginDisabled);

        // Overrides: the remembered row gates the tool, the live row does not.
        // The stricter answer stands (it never buys a looser class).
        sites_repo::set_override(
            &pool,
            LISTED,
            "browser_call_page_tool",
            Some(ToolClass::Gated),
        )
        .unwrap();
        let (token, session) = wl("f5-override", LISTED);
        let call = action_for("browser_call_page_tool", &json!({})).unwrap();
        let v = gate(
            &token,
            &session,
            "browser_call_page_tool",
            &json!({ "name": "x", "reversible": true, "side_effects": "internal" }),
            &call,
            &on(91_113, "https://f5-other.example/", &asked),
        )
        .unwrap();
        assert_eq!(v.class, ToolClass::Gated);
        assert_eq!(v.origin, OTHER, "reported under the tab's live origin");
        sites_repo::set_override(&pool, LISTED, "browser_call_page_tool", None).unwrap();
    }

    /// Rows 9-12: rule 5 runs on the tab the call lands on, named or not; the
    /// pinned lane and the host-level tools are as before.
    #[test]
    fn a_call_naming_no_tab_still_needs_the_lease_on_the_tab_it_lands_on() {
        let (_guard, pool) = policy::installed_pool_for_tests();
        seed_f5(&pool);
        let asked = std::cell::Cell::new(None);
        let held = 91_121;
        policy::release_lease(held);
        policy::acquire_lease(held, &Principal::Athena).unwrap();
        let lands_on_held = on(held, "https://f5-listed.example/", &asked);

        let (token, session) = wl("f5-lease", LISTED);
        // THE DEFECT: no `tab`, the focused tab is Athena's. Before the fix
        // the lease was never checked and the call went through.
        let snap = action_for("browser_snapshot", &json!({})).unwrap();
        let err = gate(
            &token,
            &session,
            "browser_snapshot",
            &json!({}),
            &snap,
            &lands_on_held,
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::TabLeased);
        assert_eq!(err.holder.as_deref(), Some("athena"));

        // A navigation with no `tab` lands on the same tab: refused at the gate
        // (the backend's own navigate refused it too, after the budget).
        let nav = action_for("browser_navigate", &json!({})).unwrap();
        let err = gate(
            &token,
            &session,
            "browser_navigate",
            &json!({ "url": "https://f5-listed.example/next" }),
            &nav,
            &lands_on_held,
        )
        .unwrap_err();
        assert_eq!(err.reason, RefusalCode::TabLeased);

        // The holder itself passes.
        let mine = SessionInfo {
            principal: Principal::Athena,
            ..wl("f5-lease-holder", LISTED).1
        };
        assert!(gate(
            &token,
            &mine,
            "browser_snapshot",
            &json!({}),
            &snap,
            &lands_on_held
        )
        .is_ok());

        // Host-level tools are not tied to a tab (unchanged): browser_tabs is
        // answered whatever the focused tab is.
        let tabs = action_for("browser_tabs", &json!({})).unwrap();
        asked.set(None);
        assert!(gate(
            &token,
            &session,
            "browser_tabs",
            &json!({}),
            &tabs,
            &lands_on_held
        )
        .is_ok());
        assert_eq!(asked.get(), None, "browser_tabs never asks for a tab");

        // The pinned browser-test lane is exactly as before: never resolved,
        // never lease-checked for an unnamed tab.
        let pinned_token = super::super::register_session(
            Principal::Athena,
            AllowPolicy::Pinned("http://localhost:8765".into()),
        );
        let pinned = SessionInfo {
            principal: Principal::Session("f5-pinned".into()),
            ..pinned_session()
        };
        let v = gate(
            &pinned_token,
            &pinned,
            "browser_snapshot",
            &json!({}),
            &snap,
            &lands_on_held,
        )
        .unwrap();
        assert_eq!(v.origin, "http://localhost:8765");
        assert_eq!(v.tab, None);
        assert_eq!(asked.get(), None, "the pinned lane never asks for a tab");

        policy::release_lease(held);
    }

    #[test]
    fn effects_are_what_the_gate_decides_on() {
        assert_eq!(
            action_for("browser_submit", &json!({})).unwrap().effect(),
            Effect::Write
        );
        assert_eq!(
            action_for("browser_tabs", &json!({})).unwrap().effect(),
            Effect::Meta
        );
        assert_eq!(
            action_for("browser_page_tools", &json!({}))
                .unwrap()
                .effect(),
            Effect::Read
        );
        assert!(action_for("rm_rf", &json!({})).is_none());
    }
}
