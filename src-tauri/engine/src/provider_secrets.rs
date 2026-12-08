//! BYOM provider secrets (Ollama Cloud API key, LiteLLM master key) in the OS
//! keyring.
//!
//! These two keys used to live in `app_settings`, whose `value` column is plain
//! `TEXT`, and the settings page read them back across IPC to mask them in the
//! renderer. They now live in the OS keyring under the service
//! `"personas-desktop"`, beside the Qwen key (`http_engine::secrets`), and no
//! IPC command returns them: [`is_configured`] answers presence only.
//!
//! [`move_legacy_rows`] is the one-time move for installs that still hold the
//! plain rows. It never loses a key: a row is deleted only after the keyring
//! read returns exactly the value that was written.
//!
//! Nothing here logs a secret value. Log lines name the provider only.

use personas_db::DbPool;

/// Keyring service shared by every secret this app stores.
const KEYRING_SERVICE: &str = "personas-desktop";

/// One of the provider secrets this module owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSecret {
    /// Ollama Cloud API key (`provider: "ollama"`).
    OllamaApiKey,
    /// LiteLLM proxy master key (`provider: "litellm"`).
    LitellmMasterKey,
}

impl ProviderSecret {
    pub const ALL: [ProviderSecret; 2] = [Self::OllamaApiKey, Self::LitellmMasterKey];

    /// Parse the provider id the frontend sends (`"ollama"` / `"litellm"`).
    pub fn from_provider(provider: &str) -> Option<Self> {
        match provider {
            "ollama" => Some(Self::OllamaApiKey),
            "litellm" => Some(Self::LitellmMasterKey),
            _ => None,
        }
    }

    /// The provider id, as used by `ModelProfile.provider`.
    pub fn provider(self) -> &'static str {
        match self {
            Self::OllamaApiKey => "ollama",
            Self::LitellmMasterKey => "litellm",
        }
    }

    /// The keyring account name (mirrors `qwen-api-key`).
    fn keyring_account(self) -> &'static str {
        match self {
            Self::OllamaApiKey => "ollama-api-key",
            Self::LitellmMasterKey => "litellm-master-key",
        }
    }

    /// The `app_settings` row older versions stored this secret in.
    fn legacy_row(self) -> &'static str {
        match self {
            Self::OllamaApiKey => personas_db::settings_keys::OLLAMA_API_KEY,
            Self::LitellmMasterKey => personas_db::settings_keys::LEGACY_LITELLM_MASTER_KEY_ROW,
        }
    }
}

/// Where secrets are read from and written to. The keyring in production; a
/// map in tests, so the move's ordering can be proved without an OS keychain.
pub trait SecretStore {
    fn read(&self, account: &str) -> Option<String>;
    fn write(&self, account: &str, value: &str) -> Result<(), String>;
}

/// The OS keyring (no-op on builds without the `desktop` feature).
pub struct KeyringStore;

#[cfg(feature = "desktop")]
impl SecretStore for KeyringStore {
    fn read(&self, account: &str) -> Option<String> {
        let v = keyring::Entry::new(KEYRING_SERVICE, account)
            .ok()?
            .get_password()
            .ok()?;
        (!v.is_empty()).then_some(v)
    }

    fn write(&self, account: &str, value: &str) -> Result<(), String> {
        // The keyring error text never carries the value; the account name is
        // not secret.
        keyring::Entry::new(KEYRING_SERVICE, account)
            .map_err(|e| format!("keyring entry error ({account}): {e}"))?
            .set_password(value)
            .map_err(|e| format!("keyring write failed ({account}): {e}"))
    }
}

#[cfg(not(feature = "desktop"))]
impl SecretStore for KeyringStore {
    fn read(&self, _account: &str) -> Option<String> {
        let _ = KEYRING_SERVICE;
        None
    }

    fn write(&self, _account: &str, _value: &str) -> Result<(), String> {
        Err("the OS keyring is not available in this build".into())
    }
}

/// The stored secret, for the engine's own use. Never return this across IPC.
pub fn load(secret: ProviderSecret) -> Option<String> {
    KeyringStore.read(secret.keyring_account())
}

/// Whether a secret is stored. This is the only thing the frontend learns.
pub fn is_configured(secret: ProviderSecret) -> bool {
    load(secret).is_some()
}

/// Store a secret in the keyring. Empty values are refused by the caller.
pub fn store(secret: ProviderSecret, value: &str) -> Result<(), String> {
    KeyringStore.write(secret.keyring_account(), value)
}

/// Remove a stored secret. A missing entry is not an error.
pub fn clear(secret: ProviderSecret) -> Result<(), String> {
    #[cfg(feature = "desktop")]
    {
        let entry = keyring::Entry::new(KEYRING_SERVICE, secret.keyring_account())
            .map_err(|e| format!("keyring entry error ({}): {e}", secret.keyring_account()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(format!(
                "keyring delete failed ({}): {e}",
                secret.keyring_account()
            )),
        }
    }
    #[cfg(not(feature = "desktop"))]
    {
        let _ = secret;
        Ok(())
    }
}

/// What the one-time move did, per provider. Counts only, never values.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MoveReport {
    /// Rows written to the keyring, verified, then deleted.
    pub moved: usize,
    /// Rows deleted because the keyring already held a value for the provider.
    pub dropped_superseded: usize,
    /// Rows left in place because the keyring write or the verify read failed.
    pub kept: usize,
}

/// One-time move of the legacy plain rows into the OS keyring.
///
/// Idempotent: a second run finds no rows and does nothing.
pub fn move_legacy_rows(pool: &DbPool) -> Result<MoveReport, String> {
    move_legacy_rows_with(pool, &KeyringStore)
}

/// [`move_legacy_rows`] against any [`SecretStore`].
///
/// Per provider: no row (or an empty one) -> delete the empty row, nothing to
/// move. The keyring already holds a value -> the keyring wins (the settings
/// page has only written there since this change) and the row is deleted.
/// Otherwise write the row's value, read it back, and delete the row ONLY if
/// the read returns the same value; on any failure the row stays and the next
/// boot tries again.
pub fn move_legacy_rows_with(pool: &DbPool, store: &dyn SecretStore) -> Result<MoveReport, String> {
    let conn = pool
        .get()
        .map_err(|e| format!("provider secret move: no connection: {e}"))?;
    let mut report = MoveReport::default();

    for secret in ProviderSecret::ALL {
        let row = secret.legacy_row();
        // Raw SQL rather than the settings repo: these rows are retired keys
        // that `settings_keys::validate_key` now refuses on every repo door.
        let value: Option<String> = match conn.query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            [row],
            |r| r.get(0),
        ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(format!("provider secret move: read {row}: {e}")),
        };
        let Some(value) = value else { continue };
        let value = value.trim().to_string();
        let account = secret.keyring_account();

        let safe_to_delete = if value.is_empty() {
            true
        } else if store.read(account).is_some() {
            report.dropped_superseded += 1;
            true
        } else {
            match store.write(account, &value) {
                Ok(()) if store.read(account).as_deref() == Some(value.as_str()) => {
                    report.moved += 1;
                    true
                }
                Ok(()) => {
                    tracing::warn!(
                        provider = secret.provider(),
                        "provider key written to the keyring but the read-back did not match; \
                         keeping the settings row"
                    );
                    report.kept += 1;
                    false
                }
                Err(e) => {
                    tracing::warn!(
                        provider = secret.provider(),
                        error = %e,
                        "provider key could not be written to the keyring; keeping the settings row"
                    );
                    report.kept += 1;
                    false
                }
            }
        };

        if safe_to_delete {
            conn.execute("DELETE FROM app_settings WHERE key = ?1", [row])
                .map_err(|e| format!("provider secret move: delete {row}: {e}"))?;
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// In-memory store. `fail_writes` refuses every write; `corrupt_writes`
    /// accepts a write and stores something else (a keychain that lies).
    #[derive(Default)]
    struct MapStore {
        map: RefCell<HashMap<String, String>>,
        fail_writes: bool,
        corrupt_writes: bool,
    }

    impl SecretStore for MapStore {
        fn read(&self, account: &str) -> Option<String> {
            self.map.borrow().get(account).cloned()
        }
        fn write(&self, account: &str, value: &str) -> Result<(), String> {
            if self.fail_writes {
                return Err("keychain locked".into());
            }
            let stored = if self.corrupt_writes { "x" } else { value };
            self.map
                .borrow_mut()
                .insert(account.to_string(), stored.to_string());
            Ok(())
        }
    }

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn put_row(pool: &DbPool, key: &str, value: &str) -> TestResult {
        let conn = pool.get()?;
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, datetime('now'))",
            [key, value],
        )?;
        Ok(())
    }

    /// A pool-acquire failure is an Err, never a `None`: an assertion that the
    /// row is gone must not pass because the checkout failed.
    fn row(pool: &DbPool, key: &str) -> TestResult<Option<String>> {
        let conn = pool.get()?;
        Ok(conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                [key],
                |r| r.get(0),
            )
            .ok())
    }

    #[test]
    fn moves_both_keys_then_deletes_the_rows() -> TestResult {
        let pool = personas_db::init_test_db().unwrap();
        put_row(&pool, "ollama_api_key", "sk-ollama")?;
        put_row(&pool, "litellm_master_key", "sk-litellm")?;
        let store = MapStore::default();

        let report = move_legacy_rows_with(&pool, &store).unwrap();

        assert_eq!(report.moved, 2);
        assert_eq!(store.read("ollama-api-key").as_deref(), Some("sk-ollama"));
        assert_eq!(
            store.read("litellm-master-key").as_deref(),
            Some("sk-litellm")
        );
        assert_eq!(row(&pool, "ollama_api_key")?, None);
        assert_eq!(row(&pool, "litellm_master_key")?, None);

        // Idempotent: nothing left to do.
        let again = move_legacy_rows_with(&pool, &store).unwrap();
        assert_eq!(again, MoveReport::default());
        Ok(())
    }

    #[test]
    fn a_refused_keyring_write_keeps_the_row() -> TestResult {
        let pool = personas_db::init_test_db().unwrap();
        put_row(&pool, "ollama_api_key", "sk-ollama")?;
        let store = MapStore {
            fail_writes: true,
            ..Default::default()
        };

        let report = move_legacy_rows_with(&pool, &store).unwrap();

        assert_eq!(report.kept, 1);
        assert_eq!(row(&pool, "ollama_api_key")?.as_deref(), Some("sk-ollama"));
        Ok(())
    }

    #[test]
    fn a_read_back_mismatch_keeps_the_row() -> TestResult {
        let pool = personas_db::init_test_db().unwrap();
        put_row(&pool, "litellm_master_key", "sk-litellm")?;
        let store = MapStore {
            corrupt_writes: true,
            ..Default::default()
        };

        let report = move_legacy_rows_with(&pool, &store).unwrap();

        assert_eq!(report.kept, 1);
        assert_eq!(
            row(&pool, "litellm_master_key")?.as_deref(),
            Some("sk-litellm")
        );
        Ok(())
    }

    #[test]
    fn an_existing_keyring_value_wins_and_the_row_goes() -> TestResult {
        let pool = personas_db::init_test_db().unwrap();
        put_row(&pool, "ollama_api_key", "sk-old")?;
        let store = MapStore::default();
        store.write("ollama-api-key", "sk-new").unwrap();

        let report = move_legacy_rows_with(&pool, &store).unwrap();

        assert_eq!(report.dropped_superseded, 1);
        assert_eq!(store.read("ollama-api-key").as_deref(), Some("sk-new"));
        assert_eq!(row(&pool, "ollama_api_key")?, None);
        Ok(())
    }

    #[test]
    fn retired_rows_are_refused_by_the_settings_repo() {
        let pool = personas_db::init_test_db().unwrap();
        for key in ["ollama_api_key", "litellm_master_key"] {
            assert!(
                personas_db::repos::core::settings::set(&pool, key, "sk-x").is_err(),
                "{key} must not be writable through the settings store"
            );
        }
    }

    #[test]
    fn provider_ids_round_trip() {
        for s in ProviderSecret::ALL {
            assert_eq!(ProviderSecret::from_provider(s.provider()), Some(s));
        }
        assert_eq!(ProviderSecret::from_provider("qwen"), None);
    }
}
