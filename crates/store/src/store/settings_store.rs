//! Settings: the sidebar row, `app_settings`, per-chat setup and provider accounts.

use std::collections::{BTreeMap, HashMap};

use egoista_contracts::{
    AccountContextSettings, AccountRuntimeSetting, AgentNoteSettings, ApprovalMode, BackgroundModelPreference,
    ComposerDefaults, ProviderContextSettings, ProviderContextSettingsMap, ProviderId, ProviderRuntimeSettings,
    SidebarSettings, SidebarSettingsMode, SubagentAccounts, SubagentSettings, ThreadSettings,
};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Store, StoreError, now_ms};
use crate::error::Result;
use crate::schema::settings;
use crate::store::types::{ProviderAccountSnapshotKind, StoredProviderAccount};

/// The id of a provider's own (CLI) account.
pub const DEFAULT_ACCOUNT_ID: &str = "default";

fn default_sidebar_settings() -> SidebarSettings {
    SidebarSettings { mode: SidebarSettingsMode::Classic, auto_settle_days: std::num::NonZeroU64::new(3) }
}

impl Store {
    // ---- app_settings --------------------------------------------------------

    /// One raw `app_settings` value.
    pub fn app_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT value FROM app_settings WHERE key = ?")?
            .query_row([key], |row| row.get(0))
            .optional()?)
    }

    pub fn write_app_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO app_settings (key, value) VALUES (?, ?)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![key, value])?;
        Ok(())
    }

    /// A JSON setting; a value a newer build shaped differently reads as absent.
    pub fn app_setting_json<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let Some(raw) = self.app_setting(key)? else { return Ok(None) };
        match serde_json::from_str(&raw) {
            Ok(value) => Ok(Some(value)),
            Err(_) => {
                tracing::warn!("[store] unreadable setting '{key}', using the default");
                Ok(None)
            }
        }
    }

    pub fn write_app_setting_json<T: Serialize + ?Sized>(&self, key: &str, value: &T) -> Result<()> {
        self.write_app_setting(key, &serde_json::to_string(value)?)
    }

    // ---- sidebar ---------------------------------------------------------------

    pub fn sidebar_settings(&mut self) -> Result<SidebarSettings> {
        if let Some(cached) = &self.sidebar_settings_cache {
            return Ok(cached.clone());
        }
        let (mode, days): (String, Option<i64>) = self
            .conn
            .prepare_cached("SELECT mode, auto_settle_days FROM sidebar_settings WHERE id = 1")?
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let parsed = serde_json::from_value::<SidebarSettings>(serde_json::json!({
            "mode": mode,
            "autoSettleDays": days,
        }));
        // A row a newer build shaped differently degrades, it does not keep the store from opening.
        let settings = parsed.unwrap_or_else(|_| {
            tracing::warn!("[store] unreadable sidebar settings, using defaults");
            default_sidebar_settings()
        });
        self.sidebar_settings_cache = Some(settings.clone());
        Ok(settings)
    }

    pub fn update_sidebar_settings(
        &mut self,
        mode: Option<SidebarSettingsMode>,
        auto_settle_days: Option<Option<std::num::NonZeroU64>>,
    ) -> Result<SidebarSettings> {
        let mut next = self.sidebar_settings()?;
        if let Some(mode) = mode {
            next.mode = mode;
        }
        if let Some(days) = auto_settle_days {
            next.auto_settle_days = days;
        }
        let mode = match next.mode {
            SidebarSettingsMode::Classic => "classic",
            SidebarSettingsMode::Inbox => "inbox",
        };
        self.conn
            .prepare_cached("UPDATE sidebar_settings SET mode = ?, auto_settle_days = ? WHERE id = 1")?
            .execute(params![mode, next.auto_settle_days.map(|days| days.get() as i64)])?;
        self.sidebar_settings_cache = Some(next.clone());
        Ok(next)
    }

    // ---- per chat ---------------------------------------------------------------

    pub fn thread_runtime_state(&self, thread_id: &str) -> Result<Option<serde_json::Value>> {
        let payload: Option<String> = self
            .conn
            .prepare_cached("SELECT payload FROM thread_runtime_state WHERE thread_id = ?")?
            .query_row([thread_id], |row| row.get(0))
            .optional()?;
        Ok(payload.map(|payload| serde_json::from_str(&payload)).transpose()?)
    }

    pub fn save_thread_runtime_state(&self, thread_id: &str, state: &serde_json::Value) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO thread_runtime_state (thread_id, payload) VALUES (?, ?)")?
            .execute(params![thread_id, serde_json::to_string(state)?])?;
        Ok(())
    }

    pub fn thread_approval(&self, thread_id: &str) -> Result<Option<ApprovalMode>> {
        let mode: Option<String> = self
            .conn
            .prepare_cached("SELECT mode FROM thread_approvals WHERE thread_id = ?")?
            .query_row([thread_id], |row| row.get(0))
            .optional()?;
        Ok(mode.and_then(|mode| mode.parse().ok()))
    }

    pub fn set_thread_approval(&self, thread_id: &str, mode: ApprovalMode) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO thread_approvals (thread_id, mode) VALUES (?, ?)
                 ON CONFLICT(thread_id) DO UPDATE SET mode = excluded.mode",
            )?
            .execute(params![thread_id, mode.to_string()])?;
        Ok(())
    }

    /// The chat's setup with its access level; empty when no client has chosen one.
    pub fn thread_settings(&self, thread_id: &str) -> Result<ThreadSettings> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self
            .conn
            .prepare_cached("SELECT model, effort, service_tier FROM thread_settings WHERE thread_id = ?")?
            .query_row([thread_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?;
        let (model, effort, tier) = row.unwrap_or_default();
        let value = serde_json::json!({
            "model": model,
            "effort": effort.filter(|effort| !effort.is_empty()),
            "serviceTier": tier.filter(|tier| !tier.is_empty()),
            "approval": self.thread_approval(thread_id)?,
        });
        let value = serde_json::Value::Object(
            value.as_object().into_iter().flatten().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect(),
        );
        Ok(serde_json::from_value(value).unwrap_or(ThreadSettings { approval: None, effort: None, model: None, service_tier: None }))
    }

    /// Replaces the model, effort and tier together; the access level is kept apart.
    pub fn set_thread_settings(
        &mut self,
        thread_id: &str,
        model: Option<&str>,
        effort: Option<&str>,
        service_tier: Option<&str>,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO thread_settings (thread_id, model, effort, service_tier) VALUES (?, ?, ?, ?)
                 ON CONFLICT(thread_id) DO UPDATE SET
                   model = excluded.model, effort = excluded.effort, service_tier = excluded.service_tier",
            )?
            .execute(params![thread_id, model, effort, service_tier])?;
        // The project list names each chat's model.
        self.invalidate_sidebar_threads();
        Ok(())
    }

    // ---- typed app settings -------------------------------------------------------

    pub fn background_model_preference(&self) -> Result<BackgroundModelPreference> {
        Ok(self.app_setting_json(settings::BACKGROUND_MODEL)?.unwrap_or(BackgroundModelPreference::Automatic))
    }

    pub fn update_background_model_preference(&self, preference: &BackgroundModelPreference) -> Result<()> {
        self.write_app_setting_json(settings::BACKGROUND_MODEL, preference)
    }

    pub fn provider_context_settings(&self) -> Result<ProviderContextSettingsMap> {
        Ok(self.app_setting_json(settings::PROVIDER_CONTEXT)?.unwrap_or_else(|| ProviderContextSettingsMap(HashMap::new())))
    }

    /// Empty settings drop the provider's entry.
    pub fn update_provider_context_settings(
        &self,
        provider: ProviderId,
        entry: ProviderContextSettings,
    ) -> Result<ProviderContextSettingsMap> {
        let mut next = self.provider_context_settings()?;
        if entry.window.is_none() && entry.compact_at.is_none() {
            next.0.remove(&provider);
        } else {
            next.0.insert(provider, entry);
        }
        self.write_app_setting_json(settings::PROVIDER_CONTEXT, &next)?;
        Ok(next)
    }

    pub fn provider_runtime_settings(&self) -> Result<ProviderRuntimeSettings> {
        Ok(self.app_setting_json(settings::PROVIDER_RUNTIME)?.unwrap_or_else(|| ProviderRuntimeSettings(HashMap::new())))
    }

    /// `None` returns the provider to its default runtime.
    pub fn update_provider_runtime_settings(&self, provider: ProviderId, runtime: Option<&str>) -> Result<ProviderRuntimeSettings> {
        let mut value = serde_json::to_value(self.provider_runtime_settings()?)?;
        let map = value.as_object_mut().ok_or_else(|| StoreError::Other("runtime settings".into()))?;
        match runtime {
            None => {
                map.remove(&provider.to_string());
            }
            Some(runtime) => {
                map.insert(provider.to_string(), serde_json::Value::String(runtime.to_owned()));
            }
        }
        let next: ProviderRuntimeSettings = serde_json::from_value(value)?;
        self.write_app_setting_json(settings::PROVIDER_RUNTIME, &next)?;
        Ok(next)
    }

    pub fn provider_executable_paths(&self) -> Result<BTreeMap<String, String>> {
        Ok(self.app_setting_json(settings::PROVIDER_EXECUTABLE_PATHS)?.unwrap_or_default())
    }

    /// An empty path removes the source's entry.
    pub fn update_provider_executable_path(&self, source: &str, executable: &str) -> Result<BTreeMap<String, String>> {
        let mut next = self.provider_executable_paths()?;
        if executable.is_empty() {
            next.remove(source);
        } else {
            next.insert(source.to_owned(), executable.to_owned());
        }
        self.write_app_setting_json(settings::PROVIDER_EXECUTABLE_PATHS, &next)?;
        Ok(next)
    }

    pub fn account_runtime_settings(&self) -> Result<Vec<AccountRuntimeSetting>> {
        Ok(self.app_setting_json(settings::ACCOUNT_RUNTIME)?.unwrap_or_default())
    }

    /// `entry` replaces the account's runtime; `runtime: None` drops it.
    pub fn update_account_runtime_setting(
        &self,
        provider: ProviderId,
        account_id: &str,
        runtime: Option<&str>,
    ) -> Result<Vec<AccountRuntimeSetting>> {
        let mut next: Vec<AccountRuntimeSetting> = self
            .account_runtime_settings()?
            .into_iter()
            .filter(|each| each.provider != provider || *each.account_id != *account_id)
            .collect();
        if let Some(runtime) = runtime {
            next.push(serde_json::from_value(serde_json::json!({
                "provider": provider,
                "accountId": account_id,
                "runtime": runtime,
            }))?);
        }
        self.write_app_setting_json(settings::ACCOUNT_RUNTIME, &next)?;
        Ok(next)
    }

    pub fn account_context_settings(&self) -> Result<Vec<AccountContextSettings>> {
        Ok(self.app_setting_json(settings::ACCOUNT_CONTEXT)?.unwrap_or_default())
    }

    /// Empty settings drop the account's own, so it follows its provider's again.
    pub fn update_account_context_settings(&self, entry: AccountContextSettings) -> Result<Vec<AccountContextSettings>> {
        let mut next: Vec<AccountContextSettings> = self
            .account_context_settings()?
            .into_iter()
            .filter(|each| each.provider != entry.provider || *each.account_id != *entry.account_id)
            .collect();
        if entry.settings.window.is_some() || entry.settings.compact_at.is_some() {
            next.push(entry);
        }
        self.write_app_setting_json(settings::ACCOUNT_CONTEXT, &next)?;
        Ok(next)
    }

    pub fn hidden_models(&self) -> Result<Vec<String>> {
        Ok(self.app_setting_json(settings::HIDDEN_MODELS)?.unwrap_or_default())
    }

    pub fn set_hidden_models(&self, keys: &[String]) -> Result<()> {
        self.write_app_setting_json(settings::HIDDEN_MODELS, keys)
    }

    /// Whether sub-agents may use other providers, and which accounts they run as.
    pub fn subagent_settings(&self) -> Result<SubagentSettings> {
        let other = self.app_setting(settings::SUBAGENT_OTHER_PROVIDERS)?;
        let accounts = self
            .app_setting(settings::SUBAGENT_ACCOUNTS)?
            .and_then(|value| value.parse::<SubagentAccounts>().ok());
        Ok(SubagentSettings {
            accounts,
            other_providers: match other.as_deref() {
                Some("true") => Some(true),
                Some("false") => Some(false),
                _ => None,
            },
        })
    }

    pub fn set_subagent_other_providers(&self, allowed: bool) -> Result<SubagentSettings> {
        self.write_app_setting(settings::SUBAGENT_OTHER_PROVIDERS, if allowed { "true" } else { "false" })?;
        self.subagent_settings()
    }

    pub fn set_subagent_accounts(&self, accounts: SubagentAccounts) -> Result<SubagentSettings> {
        self.write_app_setting(settings::SUBAGENT_ACCOUNTS, &accounts.to_string())?;
        self.subagent_settings()
    }

    /// Reply first is on until the user turns it off.
    pub fn agent_note_settings(&self) -> Result<AgentNoteSettings> {
        Ok(AgentNoteSettings { reply_first: self.app_setting(settings::REPLY_FIRST)?.as_deref() != Some("false") })
    }

    pub fn update_agent_note_settings(&self, reply_first: Option<bool>) -> Result<AgentNoteSettings> {
        if let Some(reply_first) = reply_first {
            self.write_app_setting(settings::REPLY_FIRST, if reply_first { "true" } else { "false" })?;
        }
        self.agent_note_settings()
    }

    /// Off until the user turns it on.
    pub fn computer_use_enabled(&self) -> Result<bool> {
        Ok(self.app_setting(settings::COMPUTER_USE)?.as_deref() == Some("true"))
    }

    pub fn set_computer_use_enabled(&self, enabled: bool) -> Result<()> {
        self.write_app_setting(settings::COMPUTER_USE, if enabled { "true" } else { "false" })
    }

    /// The desktop's provider roster; `None` until a desktop saved one.
    pub fn provider_roster(&self) -> Result<Option<Vec<String>>> {
        Ok(self.app_setting_json::<Option<Vec<String>>>(settings::PROVIDER_ROSTER)?.flatten())
    }

    pub fn set_provider_roster(&self, keys: &[String]) -> Result<()> {
        self.write_app_setting_json(settings::PROVIDER_ROSTER, keys)
    }

    /// The desktop's latest new-chat model and permission; `None` until saved.
    pub fn composer_defaults(&self) -> Result<Option<ComposerDefaults>> {
        Ok(self.app_setting_json::<Option<ComposerDefaults>>(settings::COMPOSER_DEFAULTS)?.flatten())
    }

    pub fn set_composer_defaults(&self, defaults: &ComposerDefaults) -> Result<()> {
        self.write_app_setting_json(settings::COMPOSER_DEFAULTS, defaults)
    }

    // ---- provider accounts ---------------------------------------------------------

    /// Oldest first. Rows of providers this build does not know stay untouched.
    pub fn provider_accounts(&self, provider: ProviderId) -> Result<Vec<StoredProviderAccount>> {
        let mut statement =
            self.conn.prepare_cached("SELECT * FROM provider_accounts WHERE provider = ? ORDER BY created_at, id")?;
        let rows = statement
            .query_map([provider.to_string()], |row| {
                Ok(StoredProviderAccount {
                    provider,
                    id: row.get("id")?,
                    label: row.get("label")?,
                    home: row.get("home")?,
                    managed: row.get::<_, i64>("managed")? == 1,
                    email: row.get("email")?,
                    plan: row.get("plan")?,
                    created_at: row.get("created_at")?,
                    active: row.get::<_, i64>("active")? == 1,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Fails when the provider already has an account with this id.
    pub fn add_provider_account(
        &self,
        provider: ProviderId,
        id: &str,
        label: Option<&str>,
        home: Option<&str>,
        managed: bool,
        created_at: i64,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO provider_accounts (provider, id, label, home, managed, created_at)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )?
            .execute(params![provider.to_string(), id, label, home, managed as i64, created_at])?;
        Ok(())
    }

    pub fn rename_provider_account(&mut self, provider: ProviderId, id: &str, label: &str) -> Result<()> {
        self.update_provider_account(provider, id, "UPDATE provider_accounts SET label = ?1 WHERE provider = ?3 AND id = ?4", Some(label), None)
    }

    /// The last identity this account's own sign-in check named; absent fields are cleared.
    pub fn record_provider_account_identity(
        &mut self,
        provider: ProviderId,
        id: &str,
        email: Option<&str>,
        plan: Option<&str>,
    ) -> Result<()> {
        self.update_provider_account(
            provider,
            id,
            "UPDATE provider_accounts SET email = ?1, plan = ?2 WHERE provider = ?3 AND id = ?4",
            email,
            plan,
        )
    }

    /// The default account always exists, so its row is added on its first change.
    fn update_provider_account(
        &mut self,
        provider: ProviderId,
        id: &str,
        sql: &str,
        first: Option<&str>,
        second: Option<&str>,
    ) -> Result<()> {
        self.tx(|store| {
            if id == DEFAULT_ACCOUNT_ID {
                store.conn.execute(
                    "INSERT OR IGNORE INTO provider_accounts (provider, id, managed, created_at) VALUES (?, ?, 0, ?)",
                    params![provider.to_string(), id, now_ms()],
                )?;
            }
            let changed = store.conn.prepare_cached(sql)?.execute(params![first, second, provider.to_string(), id])?;
            if changed == 0 {
                return Err(StoreError::AccountNotFound);
            }
            Ok(())
        })
    }

    /// False when there was no such account. Its snapshots go with it.
    pub fn remove_provider_account(&mut self, provider: ProviderId, id: &str) -> Result<bool> {
        self.tx(|store| {
            store.conn.execute(
                "DELETE FROM provider_account_snapshots WHERE provider = ? AND id = ?",
                params![provider.to_string(), id],
            )?;
            let removed = store
                .conn
                .execute("DELETE FROM provider_accounts WHERE provider = ? AND id = ?", params![provider.to_string(), id])?;
            Ok(removed > 0)
        })
    }

    pub fn provider_account_snapshot(
        &self,
        provider: ProviderId,
        id: &str,
        kind: ProviderAccountSnapshotKind,
    ) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT value FROM provider_account_snapshots WHERE provider = ? AND id = ? AND kind = ?")?
            .query_row(params![provider.to_string(), id, kind.as_str()], |row| row.get(0))
            .optional()?)
    }

    /// Kept only while the account exists, so a late write cannot outlive its removal.
    pub fn set_provider_account_snapshot(
        &self,
        provider: ProviderId,
        id: &str,
        kind: ProviderAccountSnapshotKind,
        value: &str,
    ) -> Result<()> {
        let provider = provider.to_string();
        self.conn
            .prepare_cached(
                "INSERT INTO provider_account_snapshots (provider, id, kind, value)
                 SELECT ?, ?, ?, ? WHERE EXISTS (
                   SELECT 1 FROM provider_accounts WHERE provider = ? AND id = ?
                 )
                 ON CONFLICT (provider, id, kind) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![provider, id, kind.as_str(), value, provider, id])?;
        Ok(())
    }

    /// The default account is active when no row is.
    pub fn set_active_provider_account(&mut self, provider: ProviderId, id: &str) -> Result<()> {
        self.tx(|store| {
            store.conn.execute(
                "UPDATE provider_accounts SET active = 0 WHERE provider = ? AND active = 1",
                [provider.to_string()],
            )?;
            if id == DEFAULT_ACCOUNT_ID {
                return Ok(());
            }
            let changed = store.conn.execute(
                "UPDATE provider_accounts SET active = 1 WHERE provider = ? AND id = ?",
                params![provider.to_string(), id],
            )?;
            if changed == 0 {
                return Err(StoreError::AccountNotFound);
            }
            Ok(())
        })
    }
}
