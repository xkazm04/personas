//! Disk layout for companion-brain. Idempotent first-run init.
//!
//! Layout:
//! ```text
//! ~/.personas/companion-brain/
//! ├── constitution.md          (copy of templates::CONSTITUTION_MD)
//! ├── identity.md              (copy of templates::IDENTITY_MD_TEMPLATE)
//! ├── episodes/                (append-only conversation + observation log)
//! ├── semantic/                (distilled facts: user/, projects/, world/)
//! │   ├── user/
//! │   ├── projects/
//! │   └── world/
//! ├── procedural/              (workflow preferences, "how to handle X")
//! └── reflections/             (identity-update journals from consolidation)
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::companion::templates::{CONSTITUTION_MD, CONSTITUTION_VERSION, IDENTITY_MD_TEMPLATE};
use crate::db::repos::core::settings as settings_repo;
use crate::db::settings_keys;
use crate::db::DbPool;
use crate::error::AppError;

/// Resolve `~/.personas/companion-brain/`. Honors PERSONAS_HOME override
/// for tests (same convention used elsewhere in the codebase).
///
/// **Under `cfg(test)` this refuses the real home.** Rust tests used to write
/// their fixtures into the operator's own brain whenever a test forgot to point
/// `PERSONAS_HOME` at a temp dir (and nothing cleaned up). A test build now gets
/// an error instead, both when the variable is unset and when it is set to the
/// real `~/.personas`.
pub fn brain_root() -> Result<PathBuf, AppError> {
    let base = if let Ok(override_dir) = std::env::var("PERSONAS_HOME") {
        PathBuf::from(override_dir)
    } else {
        let real = dirs::home_dir()
            .ok_or_else(|| AppError::Internal("could not resolve home directory".into()))?
            .join(".personas");
        #[cfg(test)]
        return Err(AppError::Internal(format!(
            "test build refuses the real brain home ({}): set PERSONAS_HOME to a temp dir (see brain::test_home::TestHome)",
            real.display()
        )));
        #[cfg(not(test))]
        real
    };
    #[cfg(test)]
    if is_real_home(&base) {
        return Err(AppError::Internal(
            "test build refuses PERSONAS_HOME pointing at the real home".into(),
        ));
    }
    Ok(base.join("companion-brain"))
}

/// Whether `base` is the operator's real `~/.personas` (test builds only).
#[cfg(test)]
fn is_real_home(base: &Path) -> bool {
    let Some(real) = dirs::home_dir().map(|h| h.join(".personas")) else {
        return false;
    };
    let norm = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    norm(base) == norm(&real)
}

/// Create the directory tree and seed constitution + identity if absent.
/// Safe to call repeatedly. Returns the resolved root.
///
/// Constitution upgrade is gated on a stored canonical version
/// (`companion_constitution_version` in `app_settings`). When the embedded
/// `CONSTITUTION_VERSION` is newer than the stored value (or no stamp exists
/// at all), the on-disk file is replaced with a timestamped backup left
/// next to it (`constitution.bak-YYYYMMDDTHHMMSS.md`) so a second upgrade
/// in a future release can't trample the user's original customization.
pub fn ensure_initialized(pool: &DbPool) -> Result<PathBuf, AppError> {
    let root = brain_root()?;
    fs::create_dir_all(&root)?;

    for sub in [
        "episodes",
        "semantic",
        "semantic/user",
        "semantic/projects",
        "semantic/world",
        "procedural",
        "reflections",
    ] {
        fs::create_dir_all(root.join(sub))?;
    }

    // Constitution: write fresh iff missing. Once on disk it's user-owned;
    // we never overwrite arbitrary edits from the embedded copy unless the
    // canonical version stamp has bumped — and even then we keep a
    // timestamped `.bak-<ts>.md` of whatever was there.
    let const_path = root.join("constitution.md");
    let stored_version: Option<u32> =
        settings_repo::get(pool, settings_keys::COMPANION_CONSTITUTION_VERSION)?
            .and_then(|s| s.parse::<u32>().ok());

    if !const_path.exists() {
        // First-run path: seed and stamp.
        fs::write(&const_path, CONSTITUTION_MD)?;
        settings_repo::set(
            pool,
            settings_keys::COMPANION_CONSTITUTION_VERSION,
            &CONSTITUTION_VERSION.to_string(),
        )?;
        tracing::info!(
            version = CONSTITUTION_VERSION,
            "companion: seeded constitution.md"
        );
    } else if stored_version.map_or(true, |v| v < CONSTITUTION_VERSION) {
        // Upgrade path. Always timestamp the backup so a second upgrade
        // doesn't clobber the first one, and only run upgrade once per
        // version bump regardless of what edits the user has made.
        let backup_name = format!("constitution.bak-{}.md", Utc::now().format("%Y%m%dT%H%M%S"));
        let backup_path = root.join(&backup_name);
        let _ = fs::copy(&const_path, &backup_path);
        fs::write(&const_path, CONSTITUTION_MD)?;
        settings_repo::set(
            pool,
            settings_keys::COMPANION_CONSTITUTION_VERSION,
            &CONSTITUTION_VERSION.to_string(),
        )?;
        tracing::info!(
            from = ?stored_version,
            to = CONSTITUTION_VERSION,
            backup = %backup_name,
            "companion: upgraded constitution.md"
        );
    }
    // else: user is on the current canonical version — leave their edits alone.

    // Identity: substitute the creation timestamp, then write iff missing.
    let now = Utc::now().to_rfc3339();
    let identity = IDENTITY_MD_TEMPLATE.replace("PLACEHOLDER_CREATED_AT", &now);
    write_if_absent(&root.join("identity.md"), &identity)?;

    Ok(root)
}

fn write_if_absent(path: &Path, contents: &str) -> Result<(), AppError> {
    if path.exists() {
        return Ok(());
    }
    fs::write(path, contents)?;
    tracing::info!(path = %path.display(), "Seeded companion-brain file");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::brain::test_home::TestHome;

    /// Fail-before: with PERSONAS_HOME unset `brain_root` resolved
    /// `~/.personas/companion-brain`, and any test that forgot a `TestHome`
    /// wrote into the operator's real brain.
    #[test]
    fn a_test_build_refuses_the_real_home() {
        let _home = TestHome::new("disk_wall_unset");
        std::env::remove_var("PERSONAS_HOME"); // TestHome's Drop restores it.
        let err = brain_root().expect_err("must not resolve the real home");
        assert!(
            err.to_string().contains("refuses the real brain home"),
            "{err}"
        );
    }

    #[test]
    fn a_test_build_refuses_a_variable_pointing_at_the_real_home() {
        let _home = TestHome::new("disk_wall_real");
        let real = dirs::home_dir().unwrap().join(".personas");
        std::env::set_var("PERSONAS_HOME", &real);
        assert!(brain_root().is_err());
    }

    #[test]
    fn a_temp_home_still_resolves() {
        let home = TestHome::new("disk_wall_ok");
        assert_eq!(brain_root().unwrap(), home.path().join("companion-brain"));
    }
}
