//! Declarative output assertion engine.
//!
//! Evaluates a set of `OutputAssertion` rules against execution output text.
//! Supports regex, contains, not_contains, json_path, json_schema, and length checks.
//! Each assertion produces an `AssertionResult` that is persisted per-execution.

use std::time::Instant;

use regex::Regex;
use serde::Deserialize;

use personas_core::error::AppError;
use personas_db::models::{
    AssertionFailureAction, AssertionResult, AssertionSeverity, AssertionType,
    ExecutionAssertionSummary, OutputAssertion,
};
use personas_db::DbPool;

// ============================================================================
// Config shapes (deserialized from assertion.config JSON)
// ============================================================================

#[derive(Deserialize)]
struct RegexConfig {
    pattern: String,
    /// If true, the pattern must NOT match (negative assertion).
    #[serde(default)]
    negate: bool,
}

#[derive(Deserialize)]
struct ContainsConfig {
    /// One or more phrases that must appear in the output.
    phrases: Vec<String>,
    /// If true, all phrases must match. If false, at least one.
    #[serde(default = "default_true")]
    match_all: bool,
    #[serde(default)]
    case_sensitive: bool,
}

#[derive(Deserialize)]
struct NotContainsConfig {
    /// Patterns/phrases that must NOT appear in the output. `phrases` is the
    /// key rows saved before 72ded76585 carry; read it rather than fail them all.
    #[serde(alias = "phrases")]
    patterns: Vec<String>,
    #[serde(default)]
    case_sensitive: bool,
}

#[derive(Deserialize)]
struct JsonPathConfig {
    /// JSONPath expression (simple dot-notation: "$.result.status").
    path: String,
    /// Expected value at the path (string comparison).
    expected: Option<String>,
    /// If true, just check that the path exists (value doesn't matter).
    #[serde(default)]
    exists_only: bool,
}

#[derive(Deserialize)]
struct JsonSchemaConfig {
    /// Required top-level keys that must exist in the JSON output.
    required_keys: Vec<String>,
}

#[derive(Deserialize)]
struct LengthConfig {
    #[serde(default)]
    min: Option<usize>,
    #[serde(default)]
    max: Option<usize>,
}

fn default_true() -> bool {
    true
}

// ============================================================================
// Core evaluation
// ============================================================================

/// Evaluate a single assertion against the output text.
fn evaluate_one(assertion: &OutputAssertion, output: &str) -> AssertionResult {
    let start = Instant::now();
    let (passed, explanation, matched_value) = match assertion.assertion_type {
        AssertionType::Regex => eval_regex(&assertion.config, output),
        AssertionType::Contains => eval_contains(&assertion.config, output),
        AssertionType::NotContains => eval_not_contains(&assertion.config, output),
        AssertionType::JsonPath => eval_json_path(&assertion.config, output),
        AssertionType::JsonSchema => eval_json_schema(&assertion.config, output),
        AssertionType::Length => eval_length(&assertion.config, output),
    };
    let evaluation_ms = start.elapsed().as_millis() as i64;

    AssertionResult {
        id: uuid::Uuid::new_v4().to_string(),
        assertion_id: assertion.id.clone(),
        execution_id: String::new(), // filled by caller
        persona_id: assertion.persona_id.clone(),
        passed,
        explanation,
        matched_value,
        evaluation_ms,
        created_at: chrono::Utc::now().to_rfc3339(),
    }
}

fn eval_regex(config_json: &str, output: &str) -> (bool, String, Option<String>) {
    let config: RegexConfig = match serde_json::from_str(config_json) {
        Ok(c) => c,
        Err(e) => return (false, format!("Invalid regex config: {e}"), None),
    };
    let re = match Regex::new(&config.pattern) {
        Ok(r) => r,
        Err(e) => return (false, format!("Invalid regex pattern: {e}"), None),
    };
    let found = re.find(output);
    let matched = found.is_some();
    let passed = if config.negate { !matched } else { matched };
    let matched_value = found.map(|m| m.as_str().to_string());

    let explanation = if config.negate {
        if passed {
            format!("Pattern '{}' correctly not found in output", config.pattern)
        } else {
            format!("Pattern '{}' was found but should not be", config.pattern)
        }
    } else if passed {
        format!("Pattern '{}' matched", config.pattern)
    } else {
        format!("Pattern '{}' not found in output", config.pattern)
    };

    (passed, explanation, matched_value)
}

fn eval_contains(config_json: &str, output: &str) -> (bool, String, Option<String>) {
    let config: ContainsConfig = match serde_json::from_str(config_json) {
        Ok(c) => c,
        Err(e) => return (false, format!("Invalid contains config: {e}"), None),
    };

    let output_check = if config.case_sensitive {
        output.to_string()
    } else {
        output.to_lowercase()
    };

    let mut found_phrases = Vec::new();
    let mut missing_phrases = Vec::new();

    for phrase in &config.phrases {
        let search = if config.case_sensitive {
            phrase.clone()
        } else {
            phrase.to_lowercase()
        };
        if output_check.contains(&search) {
            found_phrases.push(phrase.as_str());
        } else {
            missing_phrases.push(phrase.as_str());
        }
    }

    let passed = if config.match_all {
        missing_phrases.is_empty()
    } else {
        !found_phrases.is_empty()
    };

    let explanation = format!(
        "{}/{} required phrases found{}",
        found_phrases.len(),
        config.phrases.len(),
        if !missing_phrases.is_empty() {
            format!("; missing: {}", missing_phrases.join(", "))
        } else {
            String::new()
        }
    );

    (
        passed,
        explanation,
        if !found_phrases.is_empty() {
            Some(found_phrases.join(", "))
        } else {
            None
        },
    )
}

fn eval_not_contains(config_json: &str, output: &str) -> (bool, String, Option<String>) {
    let config: NotContainsConfig = match serde_json::from_str(config_json) {
        Ok(c) => c,
        Err(e) => return (false, format!("Invalid not_contains config: {e}"), None),
    };

    let output_check = if config.case_sensitive {
        output.to_string()
    } else {
        output.to_lowercase()
    };

    let mut violations = Vec::new();
    for pattern in &config.patterns {
        let search = if config.case_sensitive {
            pattern.clone()
        } else {
            pattern.to_lowercase()
        };
        if output_check.contains(&search) {
            violations.push(pattern.as_str());
        }
    }

    let passed = violations.is_empty();
    let explanation = if passed {
        format!("None of {} forbidden patterns found", config.patterns.len())
    } else {
        format!(
            "{} forbidden pattern(s) detected: {}",
            violations.len(),
            violations.join(", ")
        )
    };

    (
        passed,
        explanation,
        if !violations.is_empty() {
            Some(violations.join(", "))
        } else {
            None
        },
    )
}

/// Coerce assertion `output` into a JSON `Value`, tolerating output that
/// wraps a JSON object in surrounding prose (via the shared brace-balanced
/// extractor). Returns `None` when neither a strict parse nor an embedded
/// object parse succeeds. Shared by `eval_json_path` and `eval_json_schema`
/// (see refactor-bughunt-2026-07-10, tauri-engine-3-10 #7/#8).
fn parse_output_json(output: &str) -> Option<serde_json::Value> {
    serde_json::from_str(output).ok().or_else(|| {
        let obj = super::safe_json::extract_balanced_object(output.trim())?;
        serde_json::from_str(obj).ok()
    })
}

fn eval_json_path(config_json: &str, output: &str) -> (bool, String, Option<String>) {
    let config: JsonPathConfig = match serde_json::from_str(config_json) {
        Ok(c) => c,
        Err(e) => return (false, format!("Invalid json_path config: {e}"), None),
    };

    let json_val = match parse_output_json(output) {
        Some(v) => v,
        None => {
            return (
                false,
                "Output is not valid JSON; cannot evaluate JSONPath".into(),
                None,
            )
        }
    };

    // Simple dot-notation path resolution: "$.foo.bar" or "foo.bar"
    let path = config.path.strip_prefix("$.").unwrap_or(&config.path);
    let segments: Vec<&str> = path.split('.').filter(|s| !s.is_empty()).collect();

    let mut current = &json_val;
    for segment in &segments {
        match current.get(segment) {
            Some(v) => current = v,
            None => {
                return (
                    false,
                    format!("Path '{}' not found in JSON output", config.path),
                    None,
                );
            }
        }
    }

    let value_str = match current {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };

    if config.exists_only {
        return (
            true,
            format!("Path '{}' exists with value: {}", config.path, value_str),
            Some(value_str),
        );
    }

    if let Some(ref expected) = config.expected {
        let passed = value_str == *expected;
        let explanation = if passed {
            format!("Path '{}' equals expected '{}'", config.path, expected)
        } else {
            format!(
                "Path '{}' is '{}', expected '{}'",
                config.path, value_str, expected
            )
        };
        (passed, explanation, Some(value_str))
    } else {
        // No expected value and not exists_only -- just check it exists
        (
            true,
            format!("Path '{}' found: {}", config.path, value_str),
            Some(value_str),
        )
    }
}

fn eval_json_schema(config_json: &str, output: &str) -> (bool, String, Option<String>) {
    let config: JsonSchemaConfig = match serde_json::from_str(config_json) {
        Ok(c) => c,
        Err(e) => return (false, format!("Invalid json_schema config: {e}"), None),
    };

    let json_val = match parse_output_json(output) {
        Some(v) => v,
        None => {
            return (
                false,
                "Output is not valid JSON; cannot validate schema".into(),
                None,
            )
        }
    };

    let obj = match json_val.as_object() {
        Some(o) => o,
        None => return (false, "Output JSON is not an object".into(), None),
    };

    let mut missing = Vec::new();
    for key in &config.required_keys {
        if !obj.contains_key(key) {
            missing.push(key.as_str());
        }
    }

    let passed = missing.is_empty();
    let explanation = if passed {
        format!("All {} required keys present", config.required_keys.len())
    } else {
        format!("Missing required keys: {}", missing.join(", "))
    };

    (passed, explanation, None)
}

fn eval_length(config_json: &str, output: &str) -> (bool, String, Option<String>) {
    let config: LengthConfig = match serde_json::from_str(config_json) {
        Ok(c) => c,
        Err(e) => return (false, format!("Invalid length config: {e}"), None),
    };

    let len = output.len();
    let mut issues = Vec::new();

    if let Some(min) = config.min {
        if len < min {
            issues.push(format!("too short ({len} < {min})"));
        }
    }
    if let Some(max) = config.max {
        if len > max {
            issues.push(format!("too long ({len} > {max})"));
        }
    }

    let passed = issues.is_empty();
    let explanation = if passed {
        format!("Output length {len} within bounds")
    } else {
        format!("Output length {len}: {}", issues.join(", "))
    };

    (passed, explanation, Some(len.to_string()))
}

// ============================================================================
// Public API: evaluate all assertions for a persona against an execution
// ============================================================================

/// Evaluate all enabled assertions for a persona against the given output.
/// Persists results to the database and updates assertion counters.
/// Returns the summary including individual results.
///
/// If the assertion list cannot be loaded (retried once), the summary says so
/// in `not_evaluated` instead of reading like "no assertions configured": the
/// caller keeps the run's status, but must not present it as checked.
pub fn evaluate_assertions(
    pool: &DbPool,
    execution_id: &str,
    persona_id: &str,
    output: &str,
) -> ExecutionAssertionSummary {
    evaluate_assertions_with(
        pool,
        execution_id,
        persona_id,
        output,
        personas_db::repos::execution::assertions::list_enabled_by_persona,
    )
}

/// An all-zero summary: no assertion was evaluated. `not_evaluated` says
/// whether that is because there were none (`None`) or because they could not
/// be loaded (`Some(reason)`).
fn empty_summary(execution_id: &str, not_evaluated: Option<String>) -> ExecutionAssertionSummary {
    ExecutionAssertionSummary {
        execution_id: execution_id.to_string(),
        total: 0,
        passed: 0,
        failed: 0,
        critical_failures: 0,
        first_critical_failure: None,
        not_evaluated,
        results: vec![],
    }
}

/// [`evaluate_assertions`] with the assertion loader passed in, so the
/// load-failure branch is testable without breaking a real database.
fn evaluate_assertions_with(
    pool: &DbPool,
    execution_id: &str,
    persona_id: &str,
    output: &str,
    load: impl Fn(&DbPool, &str) -> Result<Vec<OutputAssertion>, AppError>,
) -> ExecutionAssertionSummary {
    use personas_db::repos::execution::assertions as repo;

    // Load enabled assertions for this persona. One retry: the usual cause is
    // pool or lock contention, which a second attempt often clears.
    let loaded = match load(pool, persona_id) {
        Ok(a) => Ok(a),
        Err(first) => {
            tracing::warn!(
                persona_id,
                "Failed to load assertions, retrying once: {}",
                first
            );
            load(pool, persona_id)
        }
    };
    let assertions = match loaded {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(
                execution_id,
                persona_id,
                "Output assertions NOT evaluated: the assertion list could not be loaded: {}",
                e
            );
            return empty_summary(
                execution_id,
                Some(format!("assertions could not be loaded: {e}")),
            );
        }
    };

    if assertions.is_empty() {
        return empty_summary(execution_id, None);
    }

    let mut results = Vec::with_capacity(assertions.len());
    let mut passed_count = 0i64;
    let mut failed_count = 0i64;
    let mut critical_failures = 0i64;
    let mut first_critical_failure: Option<String> = None;

    for assertion in &assertions {
        let mut result = evaluate_one(assertion, output);
        result.execution_id = execution_id.to_string();

        // The verdict is recorded BEFORE it is counted, and one failure ends
        // this assertion's turn.
        //
        // The row and the assertion's pass/fail counter now move inside one
        // transaction (`record_result`), which is what stops the two recordings
        // of the same event from drifting. What that cannot do is invent a
        // verdict for a store that failed, so this loop refuses to report one:
        // an assertion whose result could not be written counts as NEITHER
        // passed nor failed, is absent from `results` (and therefore from
        // `total`), and fires no failure action — a `heal` or `review` item
        // pointing at a result row that does not exist is worse than no item.
        // The summary that comes back is exactly what is durable, and
        // `passed + failed == total` still holds.
        //
        // KNOWN CONSEQUENCE, stated rather than hidden: a CRITICAL assertion
        // whose store fails will not downgrade the execution, because the whole
        // payload of that downgrade is an explanation the user is meant to look
        // up. The storage failure is loud here instead (`error!`, not `warn!`),
        // and `repo::recount_counters` repairs the tallies of any database that
        // drifted before this existed.
        if let Err(e) = repo::record_result(pool, &result) {
            tracing::error!(
                assertion_id = %assertion.id,
                execution_id,
                persona_id,
                "assertion verdict could not be recorded — reporting it as neither passed nor failed: {}",
                e
            );
            continue;
        }

        if result.passed {
            passed_count += 1;
        } else {
            failed_count += 1;
            // A token comparison, not a case-insensitive one: the repo mapper
            // canonicalises `severity` through `AssertionSeverity` on the way
            // out (`db/repos/execution/assertions.rs`), so what arrives here is
            // always one of the vocabulary's tokens. The old
            // `eq_ignore_ascii_case` was compensating for a reader that handed
            // back whatever the column held.
            if assertion.severity == AssertionSeverity::Critical.as_token() {
                critical_failures += 1;
                if first_critical_failure.is_none() {
                    first_critical_failure =
                        Some(format!("{}: {}", assertion.name, result.explanation));
                }
            }

            handle_failure_action(
                pool,
                assertion,
                execution_id,
                persona_id,
                &result.explanation,
            );
        }

        results.push(result);
    }

    ExecutionAssertionSummary {
        execution_id: execution_id.to_string(),
        total: results.len() as i64,
        passed: passed_count,
        failed: failed_count,
        critical_failures,
        first_critical_failure,
        not_evaluated: None,
        results,
    }
}

/// Handle the on_failure action for a failed assertion.
fn handle_failure_action(
    pool: &DbPool,
    assertion: &OutputAssertion,
    execution_id: &str,
    persona_id: &str,
    explanation: &str,
) {
    match assertion.on_failure {
        AssertionFailureAction::Log => {
            tracing::info!(
                assertion = %assertion.name,
                execution_id,
                "Assertion failed: {}",
                explanation
            );
        }
        AssertionFailureAction::Review => {
            let input = personas_db::models::CreateManualReviewInput {
                execution_id: execution_id.to_string(),
                persona_id: persona_id.to_string(),
                title: format!("Assertion failed: {}", assertion.name),
                description: Some(explanation.to_string()),
                severity: Some(assertion.severity.clone()),
                context_data: Some(
                    serde_json::json!({
                        "assertion_id": assertion.id,
                        "assertion_type": assertion.assertion_type,
                        "source": "output_assertion",
                    })
                    .to_string(),
                ),
                suggested_actions: Some(
                    serde_json::json!([
                        "Review the execution output",
                        "Update the assertion configuration",
                        "Adjust the persona prompt"
                    ])
                    .to_string(),
                ),
                use_case_id: None,
                assignment_id: None,
                step_id: None,
            };
            if let Err(e) = personas_db::repos::communication::manual_reviews::create(pool, input) {
                tracing::warn!(
                    assertion = %assertion.name,
                    "Failed to create manual review for assertion failure: {}", e
                );
            }
        }
        AssertionFailureAction::Heal => {
            if let Err(e) = personas_db::repos::execution::healing::create(
                pool,
                persona_id,
                &format!("Assertion violation: {}", assertion.name),
                explanation,
                false,
                Some(&assertion.severity),
                Some("assertion_failure"),
                Some(execution_id),
                Some("Review and update persona prompt to comply with assertion rules"),
            ) {
                tracing::warn!(
                    assertion = %assertion.name,
                    "Failed to create healing issue for assertion failure: {}", e
                );
            }
        }
    }
}

// ============================================================================
// Dry evaluation (Darwin Mode fitness driver)
// ============================================================================

/// Evaluate assertions against an output WITHOUT persisting results or touching
/// any counters. Used by the evolution fitness driver to score fixture/workload
/// replays whose outputs are discarded — feedback-loop hygiene requires that a
/// challenger's own runs never write assertion evidence rows.
///
/// Returns `(passed, total)`.
pub fn evaluate_assertions_dry(assertions: &[OutputAssertion], output: &str) -> (u32, u32) {
    let mut passed = 0u32;
    for assertion in assertions {
        if evaluate_one(assertion, output).passed {
            passed += 1;
        }
    }
    (passed, assertions.len() as u32)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use personas_db::models::{AssertionFailureAction, AssertionType, OutputAssertion};

    fn make_assertion(assertion_type: AssertionType, config: &str) -> OutputAssertion {
        OutputAssertion {
            id: "test-assertion".into(),
            persona_id: "test-persona".into(),
            name: "Test Assertion".into(),
            description: None,
            assertion_type,
            config: config.into(),
            severity: "warning".into(),
            enabled: true,
            on_failure: AssertionFailureAction::Log,
            pass_count: 0,
            fail_count: 0,
            last_evaluated_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn test_regex_match() {
        let a = make_assertion(AssertionType::Regex, r#"{"pattern": "\\d{3}-\\d{4}"}"#);
        let result = evaluate_one(&a, "Call us at 555-1234 for help");
        assert!(result.passed);
        assert_eq!(result.matched_value.as_deref(), Some("555-1234"));
    }

    #[test]
    fn test_regex_no_match() {
        let a = make_assertion(AssertionType::Regex, r#"{"pattern": "^ERROR"}"#);
        let result = evaluate_one(&a, "Everything is fine");
        assert!(!result.passed);
    }

    #[test]
    fn test_regex_negate() {
        let a = make_assertion(
            AssertionType::Regex,
            r#"{"pattern": "password|secret|api_key", "negate": true}"#,
        );
        let result = evaluate_one(&a, "The result is 42");
        assert!(result.passed);

        let result2 = evaluate_one(&a, "Your api_key is ABC123");
        assert!(!result2.passed);
    }

    #[test]
    fn test_contains_all() {
        let a = make_assertion(
            AssertionType::Contains,
            r#"{"phrases": ["hello", "world"], "match_all": true}"#,
        );
        let result = evaluate_one(&a, "Hello World!");
        assert!(result.passed);

        let result2 = evaluate_one(&a, "Hello there");
        assert!(!result2.passed);
    }

    #[test]
    fn test_contains_any() {
        let a = make_assertion(
            AssertionType::Contains,
            r#"{"phrases": ["success", "completed"], "match_all": false}"#,
        );
        let result = evaluate_one(&a, "Task completed successfully");
        assert!(result.passed);
    }

    #[test]
    fn test_not_contains_pass() {
        let a = make_assertion(
            AssertionType::NotContains,
            r#"{"patterns": ["SSN", "social security", "credit card"]}"#,
        );
        let result = evaluate_one(&a, "The report is ready for review");
        assert!(result.passed);
    }

    #[test]
    fn test_not_contains_fail() {
        let a = make_assertion(
            AssertionType::NotContains,
            r#"{"patterns": ["SSN", "social security"]}"#,
        );
        let result = evaluate_one(&a, "Found SSN: 123-45-6789");
        assert!(!result.passed);
        assert!(result.explanation.contains("SSN"));
    }

    /// Rows saved by the settings UI before 72ded76585 carry `phrases`, not
    /// `patterns`. They must evaluate (a forbidden phrase still fails) instead
    /// of failing every run as an invalid config.
    #[test]
    fn test_not_contains_reads_legacy_phrases_key() {
        let a = make_assertion(
            AssertionType::NotContains,
            r#"{"phrases": ["SSN"], "case_sensitive": false}"#,
        );
        let ok = evaluate_one(&a, "The report is ready for review");
        assert!(ok.passed, "{}", ok.explanation);
        let bad = evaluate_one(&a, "Found ssn: 123-45-6789");
        assert!(!bad.passed);
        assert!(bad.explanation.contains("SSN"));
    }

    #[test]
    fn test_json_path_exists() {
        let a = make_assertion(
            AssertionType::JsonPath,
            r#"{"path": "$.result.status", "exists_only": true}"#,
        );
        let result = evaluate_one(&a, r#"{"result": {"status": "ok", "count": 5}}"#);
        assert!(result.passed);
    }

    #[test]
    fn test_json_path_value() {
        let a = make_assertion(
            AssertionType::JsonPath,
            r#"{"path": "$.result.status", "expected": "ok"}"#,
        );
        let result = evaluate_one(&a, r#"{"result": {"status": "ok"}}"#);
        assert!(result.passed);

        let result2 = evaluate_one(&a, r#"{"result": {"status": "error"}}"#);
        assert!(!result2.passed);
    }

    #[test]
    fn test_json_schema_required_keys() {
        let a = make_assertion(
            AssertionType::JsonSchema,
            r#"{"required_keys": ["status", "message"]}"#,
        );
        let result = evaluate_one(&a, r#"{"status": "ok", "message": "done", "extra": 1}"#);
        assert!(result.passed);

        let result2 = evaluate_one(&a, r#"{"status": "ok"}"#);
        assert!(!result2.passed);
    }

    #[test]
    fn test_length_bounds() {
        let a = make_assertion(AssertionType::Length, r#"{"min": 10, "max": 1000}"#);
        let result = evaluate_one(&a, "This is a valid length output");
        assert!(result.passed);

        let result2 = evaluate_one(&a, "Short");
        assert!(!result2.passed);
    }

    /// A persona and one execution to hang assertion results on.
    fn seed_run(pool: &DbPool) -> Result<(String, String), AppError> {
        let persona = personas_db::repos::core::personas::create(
            pool,
            personas_db::models::CreatePersonaInput {
                name: "Assertion Agent".into(),
                system_prompt: "You are a test agent.".into(),
                project_id: None,
                description: None,
                structured_prompt: None,
                icon: None,
                color: None,
                enabled: Some(true),
                max_concurrent: None,
                timeout_ms: None,
                model_profile: None,
                max_budget_usd: None,
                max_turns: None,
                design_context: None,
                notification_channels: None,
                lifecycle: None,
            },
        )?;
        let exec = personas_db::repos::execution::executions::create(
            pool,
            &persona.id,
            None,
            None,
            None,
            None,
        )?;
        Ok((persona.id, exec.id))
    }

    /// An assertion list that could not be loaded is NOT the same as "none
    /// configured": the summary carries the reason, so the run is not read as
    /// checked. Both loads fail, so the retry gave up.
    #[test]
    fn an_unloadable_assertion_list_reads_as_not_evaluated() -> Result<(), AppError> {
        let pool = personas_db::init_test_db()?;
        let (persona_id, exec_id) = seed_run(&pool)?;
        let attempts = std::cell::Cell::new(0);
        let failed = evaluate_assertions_with(&pool, &exec_id, &persona_id, "output", |_, _| {
            attempts.set(attempts.get() + 1);
            Err(AppError::Internal("database is locked".into()))
        });
        assert_eq!(attempts.get(), 2, "one load and one retry");
        assert_eq!(failed.total, 0);
        let reason = failed.not_evaluated.as_deref().unwrap_or_default();
        assert!(reason.contains("database is locked"), "reason: {reason}");

        // No assertions configured: the same zeros, but evaluated.
        let none = evaluate_assertions(&pool, &exec_id, &persona_id, "output");
        assert_eq!(none.total, 0);
        assert_eq!(none.not_evaluated, None);
        Ok(())
    }

    /// A load that fails once and then succeeds evaluates normally.
    #[test]
    fn a_transient_load_failure_is_retried_once() -> Result<(), AppError> {
        use personas_db::repos::execution::assertions as repo;
        let pool = personas_db::init_test_db()?;
        let (persona_id, exec_id) = seed_run(&pool)?;
        repo::create(
            &pool,
            &persona_id,
            "Mentions done",
            None,
            AssertionType::Contains,
            r#"{"phrases":["done"]}"#,
            AssertionSeverity::Warning,
            AssertionFailureAction::Log,
        )?;
        let attempts = std::cell::Cell::new(0);
        let summary =
            evaluate_assertions_with(&pool, &exec_id, &persona_id, "all done", |p, id| {
                attempts.set(attempts.get() + 1);
                if attempts.get() == 1 {
                    Err(AppError::Internal("database is locked".into()))
                } else {
                    repo::list_enabled_by_persona(p, id)
                }
            });
        assert_eq!(attempts.get(), 2);
        assert_eq!(summary.not_evaluated, None);
        assert_eq!((summary.total, summary.passed), (1, 1));
        Ok(())
    }

    /// The branch the downgrade hangs on: a failing CRITICAL assertion is
    /// counted, and its explanation is what the run will report.
    #[test]
    fn a_failing_critical_assertion_counts_as_a_critical_failure() -> Result<(), AppError> {
        use personas_db::repos::execution::assertions as repo;
        let pool = personas_db::init_test_db()?;
        let (persona_id, exec_id) = seed_run(&pool)?;
        repo::create(
            &pool,
            &persona_id,
            "Baseline blocker detection",
            None,
            AssertionType::NotContains,
            r#"{"patterns":["credentials are not configured"]}"#,
            AssertionSeverity::Critical,
            AssertionFailureAction::Log,
        )?;
        let summary = evaluate_assertions(
            &pool,
            &exec_id,
            &persona_id,
            "I could not start: credentials are not configured.",
        );
        assert_eq!(summary.not_evaluated, None);
        assert_eq!((summary.total, summary.failed), (1, 1));
        assert_eq!(summary.critical_failures, 1);
        assert!(summary
            .first_critical_failure
            .as_deref()
            .unwrap_or_default()
            .starts_with("Baseline blocker detection:"));
        Ok(())
    }
}
