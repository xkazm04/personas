//! Scrub MCP env var VALUES out of connector definition metadata (2026-12-08).
//!
//! Until this date the MCP schema form (and the catalog's prefilled MCP
//! install) wrote the server's env map twice: once sealed, as the credential
//! field `env_vars`, and once in clear, as `connector_definitions.metadata`'s
//! top-level `env_vars` object. The metadata column is not encrypted and is
//! returned by every connector-definition fetch; nothing reads the copy (the
//! runtime spawns the server from the credential field, `mcp_tools::parse_env_vars`).
//!
//! The step rewrites every row whose metadata is a JSON object with an
//! `env_vars` OBJECT: that member becomes `env_var_keys` (the variable names,
//! in their original order). Every other member is copied byte-for-byte from
//! the stored text. It never touches the `persona_credentials` rows. A row
//! whose metadata does not parse, or whose `env_vars` is not an object, is
//! left untouched and logged by id only - a value is never logged.
//!
//! Postcondition probed by `already_applied`: no row holds a parseable
//! top-level `env_vars` object.

use rusqlite::Connection;

use personas_core::error::AppError;

use super::support::*;

pub(super) fn run(conn: &Connection) -> Result<(), AppError> {
    run_step(
        conn,
        IncrementalMigration {
            id: "connector_definitions.mcp_env_values_scrub",
            description: "Replace plaintext MCP env var values in connector definition metadata with the variable names",
            already_applied: |conn| {
                if !has_table(conn, "connector_definitions")? {
                    return Ok(true);
                }
                Ok(scan(conn)?.rewrites.is_empty())
            },
            apply: |conn| {
                let found = scan(conn)?;
                for id in &found.skipped {
                    tracing::warn!(
                        connector_definition_id = %id,
                        "mcp_env_values_scrub: metadata mentions env_vars but is not a JSON object with an env_vars object; left untouched"
                    );
                }
                let tx = conn.unchecked_transaction()?;
                for (id, metadata) in &found.rewrites {
                    let changed = tx.execute(
                        "UPDATE connector_definitions SET metadata = ?1 WHERE id = ?2",
                        rusqlite::params![metadata, id],
                    )?;
                    if changed != 1 {
                        return Err(AppError::Internal(format!(
                            "mcp_env_values_scrub: expected to rewrite 1 row for connector definition {id}, rewrote {changed}"
                        )));
                    }
                }
                tx.commit()?;
                tracing::info!(
                    rewritten = found.rewrites.len(),
                    skipped = found.skipped.len(),
                    "mcp_env_values_scrub: connector definition metadata scrubbed"
                );
                Ok(())
            },
        },
    )
}

struct Scan {
    /// `(id, new metadata text)` for every row to rewrite.
    rewrites: Vec<(String, String)>,
    /// Ids of rows that mention `env_vars` but cannot be scrubbed safely.
    skipped: Vec<String>,
}

fn scan(conn: &Connection) -> Result<Scan, AppError> {
    let mut stmt = conn.prepare(
        "SELECT id, metadata FROM connector_definitions
         WHERE metadata LIKE '%\"env\\_vars\"%' ESCAPE '\\'
         ORDER BY id",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>("id")?,
                row.get::<_, String>("metadata")?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Scan {
        rewrites: Vec::new(),
        skipped: Vec::new(),
    };
    for (id, metadata) in rows {
        match scrub_metadata(&metadata) {
            Scrub::Rewrite(next) => out.rewrites.push((id, next)),
            Scrub::Unchanged => {}
            Scrub::Unparseable => out.skipped.push(id),
        }
    }
    Ok(out)
}

#[derive(Debug, PartialEq)]
enum Scrub {
    Rewrite(String),
    /// Parses, and has no top-level `env_vars` member at all.
    Unchanged,
    /// Does not parse as an object, or its `env_vars` is not an object.
    Unparseable,
}

/// Rewrite one metadata text. Pure so the byte-for-byte promise is testable.
fn scrub_metadata(text: &str) -> Scrub {
    let Ok(serde_json::Value::Object(parsed)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return Scrub::Unparseable;
    };
    match parsed.get("env_vars") {
        None => return Scrub::Unchanged,
        Some(serde_json::Value::Object(_)) => {}
        Some(_) => return Scrub::Unparseable,
    }
    // The text is valid JSON with a top-level object (proven above), so the
    // member scanner below only has to find boundaries, not validate.
    let Some(members) = top_level_members(text) else {
        return Scrub::Unparseable;
    };
    let mut keys: Vec<String> = Vec::with_capacity(members.len());
    for m in &members {
        match serde_json::from_str::<String>(&text[m.key.0..m.key.1]) {
            Ok(k) => keys.push(k),
            Err(_) => return Scrub::Unparseable,
        }
    }
    let has_key_list = keys.iter().any(|k| k == "env_var_keys");
    let mut parts: Vec<String> = Vec::with_capacity(members.len());
    let mut placed_list = has_key_list;
    for (m, key) in members.iter().zip(&keys) {
        if key != "env_vars" {
            parts.push(text[m.key.0..m.value.1].to_string());
            continue;
        }
        // Every `env_vars` occurrence is dropped (serde keeps the last of a
        // duplicate key, so any of them may be the live one). The first one
        // is replaced in place by the name list so the member order holds.
        let base = m.value.0;
        let Some(names) = top_level_members(&text[m.value.0..m.value.1]).and_then(|inner| {
            inner
                .iter()
                .map(|im| {
                    serde_json::from_str::<String>(&text[base + im.key.0..base + im.key.1]).ok()
                })
                .collect::<Option<Vec<String>>>()
        }) else {
            return Scrub::Unparseable;
        };
        if !placed_list {
            let Ok(list) = serde_json::to_string(&names) else {
                return Scrub::Unparseable;
            };
            parts.push(format!("\"env_var_keys\":{list}"));
            placed_list = true;
        }
    }
    let open = members.first().map_or(0, |m| m.key.0);
    let close = members.last().map_or(text.len(), |m| m.value.1);
    Scrub::Rewrite(format!(
        "{}{}{}",
        &text[..open],
        parts.join(","),
        &text[close..]
    ))
}

struct Member {
    /// Byte span of the quoted key, quotes included.
    key: (usize, usize),
    /// Byte span of the value text.
    value: (usize, usize),
}

/// Byte spans of the members of the JSON object `text` (leading/trailing
/// whitespace allowed). Assumes valid JSON; returns `None` on anything else.
fn top_level_members(text: &str) -> Option<Vec<Member>> {
    let b = text.as_bytes();
    let mut i = skip_ws(b, 0);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_ws(b, i + 1);
    let mut out = Vec::new();
    if b.get(i) == Some(&b'}') {
        return Some(out);
    }
    loop {
        if b.get(i) != Some(&b'"') {
            return None;
        }
        let key_end = skip_string(b, i)?;
        let key = (i, key_end);
        i = skip_ws(b, key_end);
        if b.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(b, i + 1);
        let value_end = skip_value(b, i)?;
        out.push(Member {
            key,
            value: (i, value_end),
        });
        i = skip_ws(b, value_end);
        match b.get(i) {
            Some(b',') => i = skip_ws(b, i + 1),
            Some(b'}') => return Some(out),
            _ => return None,
        }
    }
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while matches!(b.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

/// `b[i]` is the opening quote; returns the index just past the closing one.
fn skip_string(b: &[u8], mut i: usize) -> Option<usize> {
    i += 1;
    loop {
        match b.get(i)? {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
}

/// Returns the index just past the value starting at `b[i]`.
fn skip_value(b: &[u8], mut i: usize) -> Option<usize> {
    match b.get(i)? {
        b'"' => skip_string(b, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            loop {
                match b.get(i)? {
                    b'"' => {
                        i = skip_string(b, i)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        _ => {
            while !matches!(
                b.get(i),
                None | Some(b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
            ) {
                i += 1;
            }
            Some(i)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "ghp_secret_value_123";

    fn insert(conn: &Connection, id: &str, metadata: &str) -> Result<(), AppError> {
        let n = conn.execute(
            "INSERT INTO connector_definitions (id, name, label, metadata, created_at, updated_at)
             VALUES (?1, ?1, ?1, ?2, datetime('now'), datetime('now'))",
            rusqlite::params![id, metadata],
        )?;
        assert_eq!(n, 1);
        Ok(())
    }

    fn metadata_of(conn: &Connection, id: &str) -> Result<String, AppError> {
        Ok(conn.query_row(
            "SELECT metadata FROM connector_definitions WHERE id = ?1",
            [id],
            |row| row.get::<_, String>("metadata"),
        )?)
    }

    fn credential_rows(conn: &Connection) -> Result<Vec<(String, String)>, AppError> {
        let mut stmt =
            conn.prepare("SELECT id, encrypted_data FROM persona_credentials ORDER BY id")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>("id")?,
                    row.get::<_, String>("encrypted_data")?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Drives the step on a fully migrated database (the boot path): values
    /// go, names and every other member stay, a second run is a no-op, and
    /// the malformed / unrelated / credential rows are untouched.
    #[test]
    fn scrubs_values_keeps_names_and_leaves_everything_else() -> Result<(), AppError> {
        let pool = crate::init_test_db()?;
        let conn = pool.get()?;

        let mcp = format!(
            r#"{{"connection_type":"stdio","template_enabled":false,"env_vars":{{"GITHUB_TOKEN":"{SECRET}","EMPTY":""}},"note":"keep é 1.50"}}"#
        );
        let malformed = format!(r#"{{"env_vars":{{"A":"{SECRET}"}}"#);
        let unrelated = r#"{"auth_type":"api_key","template_enabled":true}"#;
        insert(&conn, "mcp", &mcp)?;
        insert(&conn, "malformed", &malformed)?;
        insert(&conn, "unrelated", unrelated)?;
        conn.execute(
            "INSERT INTO persona_credentials (id, name, service_type, encrypted_data, iv, metadata, created_at, updated_at)
             VALUES ('cred', 'c', 'mcp_x', 'sealed-bytes', 'iv', ?1, datetime('now'), datetime('now'))",
            [&mcp],
        )?;
        let creds_before = credential_rows(&conn)?;
        let cred_meta_before: String = conn.query_row(
            "SELECT metadata FROM persona_credentials WHERE id = 'cred'",
            [],
            |row| row.get("metadata"),
        )?;

        run(&conn)?;

        let after = metadata_of(&conn, "mcp")?;
        assert!(!after.contains(SECRET), "value survived the scrub");
        assert_eq!(
            after,
            r#"{"connection_type":"stdio","template_enabled":false,"env_var_keys":["GITHUB_TOKEN","EMPTY"],"note":"keep é 1.50"}"#
        );
        assert_eq!(metadata_of(&conn, "malformed")?, malformed);
        assert_eq!(metadata_of(&conn, "unrelated")?, unrelated);
        assert_eq!(credential_rows(&conn)?, creds_before);
        let cred_meta_after: String = conn.query_row(
            "SELECT metadata FROM persona_credentials WHERE id = 'cred'",
            [],
            |row| row.get("metadata"),
        )?;
        assert_eq!(cred_meta_after, cred_meta_before);

        // Second run: the postcondition holds, nothing changes.
        run(&conn)?;
        assert_eq!(metadata_of(&conn, "mcp")?, after);
        assert_eq!(metadata_of(&conn, "malformed")?, malformed);
        Ok(())
    }

    #[test]
    fn scrub_is_byte_preserving_and_refuses_odd_shapes() {
        // Whitespace and nested values elsewhere are copied as written.
        assert_eq!(
            scrub_metadata(r#"{ "a" : [1, {"b":"}"}] , "env_vars":{"K":"v\"x"} }"#),
            Scrub::Rewrite(r#"{ "a" : [1, {"b":"}"}],"env_var_keys":["K"] }"#.to_string())
        );
        // An existing name list wins; the value map is dropped.
        assert_eq!(
            scrub_metadata(r#"{"env_var_keys":["K"],"env_vars":{"K":"v"}}"#),
            Scrub::Rewrite(r#"{"env_var_keys":["K"]}"#.to_string())
        );
        assert_eq!(
            scrub_metadata(r#"{"env_vars":{}}"#),
            Scrub::Rewrite(r#"{"env_var_keys":[]}"#.to_string())
        );
        assert_eq!(scrub_metadata(r#"{"x":"env_vars"}"#), Scrub::Unchanged);
        assert_eq!(scrub_metadata(r#"{"env_vars":"A=b"}"#), Scrub::Unparseable);
        assert_eq!(scrub_metadata(r#"["env_vars"]"#), Scrub::Unparseable);
        assert_eq!(scrub_metadata("not json env_vars"), Scrub::Unparseable);
    }
}
