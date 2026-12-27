//! Offline pre-GA conversion. Only the budget document is replaced. The
//! previous declarations and their matching health reports are backed up as
//! exact UTF-8 byte strings before that single activation point. No old writer
//! can honor a new lock, so the operator must drain all old clients first.
use super::budget::{self, BudgetConfig, BudgetPolicy, BudgetSnapshot, UserBudget};
use super::state::LOCK_FILE_NAME;
use crate::fs_private::{
    ensure_private_dir, open_private_read_optional, try_acquire_private_lock,
    write_private_file_atomic,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Read, path::Path};

const ARCHIVE: &str = "search-pre-v2.backup.json";
const STATE: &str = "search-state.json";
const MAX_HEALTH: usize = 2 * 1024 * 1024;
const MAX_BACKUP: usize = 9 * 1024 * 1024;

#[derive(Serialize)]
pub struct MigrationOutput {
    pub status: &'static str,
    pub budget_version: u8,
    pub declarations: usize,
    pub provider_reports: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
}

impl std::fmt::Display for MigrationOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            "ready" | "resume" => write!(f,
                "{} declarations and {} provider reports are ready. Stop all MCP clients, daemon and CLI writers sharing this state directory. Upgrade them together and run pleb session migrate --writers-drained.",
                self.declarations,self.provider_reports),
            "activated" => write!(f, "Activated budget version {}. Verified private backup at {ARCHIVE}. Confirm free allowances with pleb auth budget PROVIDER --free.",self.budget_version),
            _ => write!(f, "No conversion needed. Budget version {} is ready.",self.budget_version),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyConfig {
    policy: Option<BudgetPolicy>,
    #[serde(deserialize_with = "super::budget::unique_map")]
    providers: BTreeMap<String, LegacyBudget>,
}

// Both pre-upgrade writers always serialized paid, declaration time and spend.
// An older paid=false is insufficient evidence for the new free-only policy.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBudget {
    allowance: Option<u64>,
    period: Option<budget::AllowancePeriod>,
    paid: bool,
    declared_at_epoch_secs: u64,
    spent: u64,
    #[serde(default)]
    spent_period_key: String,
    #[serde(default)]
    builtin: bool,
}

#[derive(Deserialize)]
struct LegacyHealth {
    key_fingerprint: Option<String>,
    budget: Option<budget::Record<BudgetSnapshot>>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Archive {
    budget: Option<String>,
    health: Option<String>,
}

impl Archive {
    fn load(dir: &Path) -> Result<Self> {
        let budget = budget::read_config_bytes(dir)?
            .map(String::from_utf8)
            .transpose()?;
        let health = read_health(&dir.join(STATE))?
            .map(String::from_utf8)
            .transpose()?;
        Ok(Self { budget, health })
    }

    fn convert(&self) -> Result<BudgetConfig> {
        let mut config = BudgetConfig::default();
        if let Some(source) = &self.budget {
            let budget::Record(legacy): budget::Record<LegacyConfig> = serde_json::from_str(source)
                .context(
                    "unsupported or damaged pre-upgrade search budget. No files were replaced",
                )?;
            config.policy = legacy.policy;
            for (name, u) in legacy.providers {
                config.providers.insert(
                    name,
                    UserBudget {
                        allowance: u.allowance,
                        period: u.period,
                        paid: u.paid,
                        free: false,
                        declared_at_epoch_secs: u.declared_at_epoch_secs,
                        spent: u.spent,
                        spent_period_key: u.spent_period_key,
                        // Older writers could leave the built-in bit set on a declaration.
                        builtin: u.builtin && u.declared_at_epoch_secs == 0,
                    },
                );
            }
        }
        if let Some(source) = &self.health {
            let entries: BTreeMap<String, LegacyHealth> =
                budget::decode_unique_map(source.as_bytes())?;
            for (provider, entry) in entries {
                if let Some(budget::Record(snapshot)) = entry.budget {
                    let key = entry
                        .key_fingerprint
                        .context("pre-upgrade credit report has no account identity")?;
                    config.book.import_report(&provider, &key, snapshot)?;
                }
            }
        }
        config.validate()?;
        Ok(config)
    }
}

pub(super) fn read_health(path: &Path) -> Result<Option<Vec<u8>>> {
    read_capped(path, MAX_HEALTH)
}

fn read_capped(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    let Some(file) = open_private_read_optional(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "pre-upgrade file exceeds the conversion limit"
    );
    Ok(Some(bytes))
}

/// The previous versions could have written provider balances only to
/// disposable health data. Neither a first search nor clear may erase them.
pub(super) fn require_fresh(dir: &Path) -> Result<()> {
    ensure!(
        open_private_read_optional(&dir.join(ARCHIVE))?.is_none(),
        "missing active search budget. Check the private backup and run pleb session migrate"
    );
    ensure!(
        !has_reports(dir)?,
        "pre-upgrade provider reports require pleb session migrate"
    );
    Ok(())
}

fn has_reports(dir: &Path) -> Result<bool> {
    let Some(bytes) = read_health(&dir.join(STATE))? else {
        return Ok(false);
    };
    let entries: BTreeMap<String, LegacyHealth> =
        budget::decode_unique_map(&bytes).context("cannot verify legacy search reports")?;
    Ok(entries.values().any(|e| e.budget.is_some()))
}

pub(crate) fn before_health_write(dir: &Path) -> Result<()> {
    if has_reports(dir)? || open_private_read_optional(&dir.join(ARCHIVE))?.is_some() {
        budget::read_budget_config_strict(dir)?;
    }
    Ok(())
}

fn describe(
    status: &'static str,
    config: &BudgetConfig,
    source: Option<String>,
) -> MigrationOutput {
    MigrationOutput {
        status,
        budget_version: config.version,
        declarations: config.providers.len(),
        provider_reports: config.book.report_count(),
        backup: source.as_ref().map(|_| ARCHIVE),
        source_sha256: source,
    }
}

/// Preview is read-only. A repeat after activation always reads live state.
/// It never overlays that state with the pre-upgrade recovery copy.
pub fn migrate(dir: &Path, writers_drained: bool) -> Result<MigrationOutput> {
    let _locks = if writers_drained {
        ensure_private_dir(dir)?;
        let daemon = crate::daemon::try_acquire_daemon_lock(dir)?
            .context("daemon is active. Stop it before migrating")?;
        let state = try_acquire_private_lock(&dir.join(LOCK_FILE_NAME))?
            .context("a search writer is active. Drain writers and retry")?;
        Some((daemon, state))
    } else {
        None
    };

    let inputs = Archive::load(dir)?;
    let existing = read_capped(&dir.join(ARCHIVE), MAX_BACKUP)?;
    if let Some(source) = inputs.budget.as_deref() {
        if let Ok(config) = budget::decode_current(source.as_bytes()) {
            if let Some(digest) = config.migrated_from.as_ref() {
                ensure!(
                    existing.as_deref().map(crate::sha256_hex).as_ref() == Some(digest),
                    "recovery copy is missing or changed. The active ledger is unchanged"
                );
            }
            return Ok(describe("current", &config, config.migrated_from.clone()));
        }
    }
    let mut config = inputs.convert()?;
    if inputs.budget.is_none() && config.book.report_count() == 0 && existing.is_none() {
        return Ok(describe("fresh", &config, None));
    }
    let archive = serde_json::to_vec(&inputs)?;
    ensure!(
        archive.len() <= MAX_BACKUP,
        "recovery copy exceeds conversion limit"
    );
    if let Some(bytes) = &existing {
        ensure!(
            bytes == &archive,
            "recovery copy and live pre-upgrade inputs differ. Refusing to overwrite either"
        );
    }
    let digest = crate::sha256_hex(&archive);
    config.migrated_from = Some(digest.clone());
    let staged = serde_json::to_vec(&config)?;
    ensure!(
        staged.len() as u64 <= budget::MAX_CONFIG_BYTES
            && budget::decode_current(&staged)? == config,
        "cannot verify staged search budget"
    );
    if !writers_drained {
        return Ok(describe(
            if existing.is_some() {
                "resume"
            } else {
                "ready"
            },
            &config,
            Some(digest),
        ));
    }
    let location = dir.join(ARCHIVE);
    if existing.is_none() {
        write_private_file_atomic(&location, &archive)?;
    }
    let saved = read_capped(&location, MAX_BACKUP)?.context("missing recovery copy")?;
    ensure!(
        crate::sha256_hex(&saved) == digest && serde_json::from_slice::<Archive>(&saved)? == inputs,
        "failed to verify recovery copy"
    );
    crate::fs_private::sync_private_dir(dir)?;
    ensure!(
        Archive::load(dir)? == inputs,
        "pre-upgrade state changed before activation"
    );
    budget::save_budget_config(dir, &config)?;
    ensure!(
        budget::read_budget_config_strict(dir)? == config,
        "failed to verify active search budget"
    );
    Ok(describe("activated", &config, Some(digest)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_state::TempStateDir;
    use std::os::unix::fs::MetadataExt;

    const BUDGET: &str = "search-budgets.json";
    const OLD: &str = r#"{"policy":"free-only","providers":{"exa":{"allowance":10,"period":"once","paid":false,"spent":2,"declared_at_epoch_secs":22,"spent_period_key":"once:22","builtin":true}}}"#;
    const HEALTH: &str = r#"{"brave":{"key_fingerprint":"01abcdef23456789","budget":{"remaining":0,"limit":10,"source":"header","observed_at_epoch_secs":100}}}"#;

    #[test]
    fn interrupted_backup_then_activation_then_repeated_upgrade_preserves_new_activity() {
        for stage in ["write", "flush", "rename", "directory"] {
            let state = TempStateDir::new();
            let dir = state.path();
            state.write_private_file(BUDGET, OLD);
            state.write_private_file(STATE, HEALTH);
            let receipt = state.write_private_file("evidence/archive/projection.md", "identical");
            assert_eq!(migrate(dir, false).unwrap().status, "ready");
            assert!(!state.join(ARCHIVE).exists());
            crate::fs_private::fail_next_atomic_write_at(stage);
            assert!(migrate(dir, true).is_err());
            assert_eq!(std::fs::read(state.join(BUDGET)).unwrap(), OLD.as_bytes());
            // Simulate an interruption after the backup, then at every
            // activation boundary. The source must never be re-imported.
            let inputs = Archive::load(dir).unwrap();
            let archive = serde_json::to_vec(&inputs).unwrap();
            if !state.join(ARCHIVE).exists() {
                state.write_private_file(ARCHIVE, &archive);
            }
            assert_eq!(migrate(dir, false).unwrap().status, "resume");
            crate::fs_private::fail_next_atomic_write_at(stage);
            assert!(migrate(dir, true).is_err());
            let status = migrate(dir, true).unwrap();
            assert_eq!(
                status.status,
                if stage == "directory" {
                    "current"
                } else {
                    "activated"
                }
            );
            let mut config = budget::read_budget_config_strict(dir).unwrap();
            let exa = &config.providers["exa"];
            assert!(!exa.free && !exa.paid && !exa.builtin);
            assert_eq!((exa.allowance, exa.spent), (Some(10), 2));
            assert_eq!(config.policy, Some(BudgetPolicy::FreeOnly));
            assert_eq!(config.book.report_count(), 1);
            config
                .providers
                .get_mut("exa")
                .unwrap()
                .record_spend(3, 100);
            budget::save_budget_config(dir, &config).unwrap();
            assert_eq!(migrate(dir, true).unwrap().status, "current");
            assert_eq!(budget::read_budget_config_strict(dir).unwrap(), config);
            assert_eq!(std::fs::read(&receipt).unwrap(), b"identical");
            let backup = state.join(ARCHIVE);
            assert_eq!(std::fs::metadata(&backup).unwrap().mode() & 0o777, 0o600);
            assert_eq!(std::fs::read(backup).unwrap(), archive);
        }
    }

    #[test]
    fn a_legacy_health_only_report_survives_clear_and_invalid_backups() {
        let state = TempStateDir::new();
        let dir = state.path();
        state.write_private_file(STATE, HEALTH);
        assert!(super::super::clear_search_state(dir).is_err());
        assert!(budget::set_saved_policy(dir, BudgetPolicy::Ignore).is_err());
        assert_eq!(std::fs::read(state.join(STATE)).unwrap(), HEALTH.as_bytes());
        state.write_private_file(ARCHIVE, b"unexpected");
        assert!(migrate(dir, true).is_err());
        assert_eq!(std::fs::read(state.join(ARCHIVE)).unwrap(), b"unexpected");
        std::fs::remove_file(state.join(ARCHIVE)).unwrap();
        assert_eq!(migrate(dir, true).unwrap().status, "activated");
        super::super::clear_search_state(dir).unwrap();
        assert_eq!(migrate(dir, true).unwrap().provider_reports, 1);
    }

    #[test]
    fn unknown_versions_duplicate_entries_and_live_writers_refuse_conversion() {
        let state = TempStateDir::new();
        let dir = state.path();
        for raw in [
            r#"{"version":4,"providers":{}}"#,
            r#"{"providers":{"exa":{},"exa":{}}}"#,
            r#"{"providers":{"exa":{"unknown":false}}}"#,
            r#"{"providers":{"exa":{"paid":true,"free":true}}}"#,
        ] {
            state.write_private_file(BUDGET, raw);
            assert!(migrate(dir, true).is_err());
            assert_eq!(std::fs::read(state.join(BUDGET)).unwrap(), raw.as_bytes());
            assert!(!state.join(ARCHIVE).exists());
        }
        state.write_private_file(BUDGET, OLD);
        let _held = crate::fs_private::acquire_private_lock(&state.join(LOCK_FILE_NAME)).unwrap();
        assert!(migrate(dir, true).is_err());
        assert!(!state.join(ARCHIVE).exists());
    }
}
