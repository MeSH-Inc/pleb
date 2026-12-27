//! Offline pre-GA conversion. No old writer knows the live ledger path. The
//! previous declarations and their matching health reports are backed up as
//! exact UTF-8 byte strings before that single activation point. No old writer
//! can honor a new lock, so the operator must drain all old clients first.
use super::budget::{self, BudgetConfig, BudgetPolicy, BudgetSnapshot, GrantOrigin, UserBudget};
use super::state::LOCK_FILE_NAME;
use crate::fs_private::{
    ensure_private_dir, open_private_read_optional, try_acquire_private_lock,
    write_private_file_atomic,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Read, path::Path};

const LEGACY: &str = "search-budgets.json";
const ARCHIVE: &str = "search-pre-v2.backup.json";
const ACTIVATED: &str = "search-v2.active";
const STATE: &str = "search-state.json";
pub(super) const MAX_HEALTH: usize = 2 * 1024 * 1024;
const MAX_BACKUP: usize = 9 * 1024 * 1024;

#[derive(Serialize)]
pub struct MigrationOutput {
    pub status: &'static str,
    pub budget_version: u8,
    pub declarations: usize,
    pub provider_reports: usize,
    pub needs_redeclaration: Vec<String>,
    pub limits_only: Vec<String>,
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
        }?;
        if !self.limits_only.is_empty() {
            write!(f, " Reports for {} set upper limits only. Refresh or declare a verified balance before free-only use.", self.limits_only.join(", "))?;
        }
        for name in &self.needs_redeclaration {
            write!(f, " An old writer may have overwritten {name}'s grant. Check the account and redeclare its remaining credits before automatic use.")?;
        }
        Ok(())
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

impl LegacyBudget {
    fn origin(&self, name: &str) -> GrantOrigin {
        if !self.builtin {
            return GrantOrigin::Declared;
        }
        if self.declared_at_epoch_secs == 0 {
            return GrantOrigin::Builtin;
        }
        // Both legacy writers left the built-in bit on explicit grants.
        // A later successful request could replace even a one-time pool
        // with Exa's monthly estimate. Only those two shapes are ambiguous.
        if name == "exa"
            && self.period == Some(budget::AllowancePeriod::Monthly)
            && matches!(self.allowance, Some(2_500 | 1_428))
        {
            return GrantOrigin::NeedsRedeclaration;
        }
        GrantOrigin::Declared
    }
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
        let budget = read_capped(&dir.join(LEGACY), budget::MAX_CONFIG_BYTES as usize)?
            .map(String::from_utf8)
            .transpose()?;
        let health = read_health(&dir.join(STATE))?
            .map(String::from_utf8)
            .transpose()?;
        Ok(Self { budget, health })
    }

    // Keep advisory measurements at the same path. Remove only financial
    // fields once they have moved to the live ledger. This deterministic
    // second image is also the only partial-retirement state we can resume.
    fn retired_health(&self) -> Result<Option<String>> {
        let Some(raw) = &self.health else {
            return Ok(None);
        };
        let mut entries = crate::json_fields::object(raw.as_bytes())?;
        let mut changed = false;
        for entry in entries.values_mut() {
            let mut fields = crate::json_fields::object(entry.get().as_bytes())?;
            if fields.remove("budget").is_some() {
                changed = true;
                *entry = serde_json::value::to_raw_value(&fields)?;
            }
        }
        if !changed {
            return Ok(Some(raw.clone()));
        }
        let result = serde_json::to_string(&entries)?;
        ensure!(result.len() <= MAX_HEALTH, "retired health data too large");
        Ok(Some(result))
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
                let origin = u.origin(&name);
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
                        origin,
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
                    // The old readers could infer missing usage as zero or
                    // round a period boundary. Keep the constraint without
                    // inheriting either authority to spend or a reset date.
                    use budget::BudgetSource;
                    ensure!(
                        matches!(
                            (provider.as_str(), snapshot.source),
                            ("brave", BudgetSource::Header)
                                | ("tavily" | "firecrawl", BudgetSource::UsageEndpoint)
                        ),
                        "unsupported pre-upgrade credit report"
                    );
                    let ceiling = BudgetSnapshot {
                        source: BudgetSource::Ceiling,
                        cycle_start_epoch_secs: None,
                        cycle_end_epoch_secs: None,
                        ..snapshot
                    };
                    config.book.import_report(&provider, &key, ceiling)?;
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
    if path.file_name().is_some_and(|name| name == ARCHIVE) {
        ensure!(crate::anchored_file::is_private_regular_file(&file.metadata()?),
            "search recovery copy is not private. Restore its owner-only permissions before migrating");
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "pre-upgrade file exceeds the conversion limit"
    );
    Ok(Some(bytes))
}

/// A one-time format receipt is separate from the document an old writer
/// can replace. It holds no balances. After publication, the absence of a
/// ledger or a return to pre-upgrade bytes is never an installation or a
/// resumable conversion, even when every legacy byte matches the backup.
fn receipt(config: &BudgetConfig) -> &str {
    config.migrated_from.as_deref().unwrap_or("fresh")
}

pub(super) fn check_activation(dir: &Path, config: &BudgetConfig) -> Result<bool> {
    let Some(saved) = read_capped(&dir.join(ACTIVATED), 64)? else {
        return Ok(false);
    };
    ensure!(saved == receipt(config).as_bytes(),
        "the search budget differs from its activation record. Preserve both and recover the latest active ledger");
    Ok(true)
}

pub(super) fn record_activation(dir: &Path, config: &BudgetConfig) -> Result<()> {
    write_private_file_atomic(&dir.join(ACTIVATED), receipt(config).as_bytes())?;
    ensure!(
        check_activation(dir, config)?,
        "cannot verify budget activation record"
    );
    Ok(())
}

/// Pre-upgrade writers may ignore newly introduced fields when saving.
/// Keep their entire namespace separate. Never choose one of two active
/// versions or fold older counters into a ledger that might include them.
pub(super) fn require_retired(dir: &Path) -> Result<()> {
    ensure!(open_private_read_optional(&dir.join(LEGACY))?.is_none(),
        "both current and pre-upgrade search budgets exist. Stop all writers and inspect pleb session migrate before searching");
    ensure!(!has_reports(dir)?,
        "a pre-upgrade provider report exists alongside the live ledger. Stop old writers and reconcile search-state.json before searching");
    Ok(())
}

/// The recovery copy is verified before ledger publication. Only the
/// original, unchanged legacy document can be retired. If either changed,
/// the files stay in place for local reconciliation.
fn finish_activation(dir: &Path, config: &BudgetConfig, backup: Option<&[u8]>) -> Result<()> {
    let live = budget::read_config_bytes(dir)?.context("missing new credit ledger")?;
    ensure!(
        budget::decode_current(&live)? == *config,
        "new credit ledger changed during activation"
    );
    let root =
        crate::fs_private::AnchoredDir::open_readonly(dir)?.context("missing state directory")?;
    if let Some(saved) = backup {
        ensure!(
            config.migrated_from.as_deref() == Some(crate::sha256_hex(saved).as_str()),
            "recovery copy does not match the ledger"
        );
        let source: Archive = serde_json::from_slice(saved)?;
        let current = Archive::load(dir)?;
        let retired = source.retired_health()?;
        // The legacy declaration is retired first. An old writer can
        // change just the health file, including on health-only installs.
        ensure!(
            current == source
                || (current.budget.is_none()
                    && (current.health == source.health || current.health == retired)),
            "pre-upgrade input changed before retirement. Preserving both versions"
        );
        if current.budget.is_some() || current.health != retired {
            let mut staged = source.convert()?;
            staged.migrated_from.clone_from(&config.migrated_from);
            ensure!(
                staged == *config,
                "ledger has new activity. Preserving both versions"
            );
        }
        if current.budget.is_some() {
            root.unlink(LEGACY)?;
            root.sync()?;
        }
        if current.health != retired {
            let clean = retired.context("missing replacement for legacy reports")?;
            root.write_file_atomic(STATE, clean.as_bytes(), true)?;
        }
    }
    require_retired(dir)?;
    root.sync()?;
    record_activation(dir, config)
}

fn require_unactivated(dir: &Path) -> Result<()> {
    ensure!(open_private_read_optional(&dir.join(ACTIVATED))?.is_none(),
        "a previously activated search ledger is missing or has been replaced by an old writer. Drain all writers and recover the latest active ledger before searching. The pre-upgrade backup cannot restore later spending");
    Ok(())
}

/// The previous versions could have written provider balances only to
/// disposable health data. Neither a first search nor clear may erase them.
pub(super) fn require_fresh(dir: &Path) -> Result<()> {
    require_unactivated(dir)?;
    ensure!(
        open_private_read_optional(&dir.join(LEGACY))?.is_none(),
        "pre-upgrade search budget requires pleb session migrate"
    );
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
    contains_reports(read_health(&dir.join(STATE))?.as_deref())
}

fn contains_reports(raw: Option<&[u8]>) -> Result<bool> {
    let Some(bytes) = raw else { return Ok(false) };
    let entries: BTreeMap<String, LegacyHealth> =
        budget::decode_unique_map(bytes).context("cannot verify legacy search reports")?;
    Ok(entries.values().any(|e| e.budget.is_some()))
}

/// Writers can retain advisory fields from this same validated document.
pub(crate) fn before_health_write(dir: &Path) -> Result<Option<Vec<u8>>> {
    let raw = read_health(&dir.join(STATE))?;
    if contains_reports(raw.as_deref())?
        || open_private_read_optional(&dir.join(ARCHIVE))?.is_some()
    {
        budget::read_budget_config_strict(dir)?;
    }
    Ok(raw)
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
        limits_only: config.book.limited_providers(),
        needs_redeclaration: config
            .providers
            .iter()
            .filter(|(_, u)| u.origin == GrantOrigin::NeedsRedeclaration)
            .map(|(name, _)| name.clone())
            .collect(),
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
        let attempts = super::credits::drain_attempts(dir)?;
        let state = try_acquire_private_lock(&dir.join(LOCK_FILE_NAME))?
            .context("a search writer is active. Drain writers and retry")?;
        Some((daemon, attempts, state))
    } else {
        None
    };

    let existing = read_capped(&dir.join(ARCHIVE), MAX_BACKUP)?;
    if let Some(source) = budget::read_config_bytes(dir)? {
        let config = budget::decode_current(&source)?;
        if let Some(digest) = config.migrated_from.as_ref() {
            ensure!(
                existing.as_deref().map(crate::sha256_hex).as_ref() == Some(digest),
                "recovery copy is missing or changed. The active ledger is unchanged"
            );
        }
        // The ledger rename may have completed before the format
        // receipt. Resume only by sealing this live document in place.
        if !check_activation(dir, &config)? {
            if !writers_drained {
                return Ok(describe("resume", &config, config.migrated_from.clone()));
            }
            finish_activation(dir, &config, existing.as_deref())?;
        } else {
            require_retired(dir)?;
        }
        return Ok(describe("current", &config, config.migrated_from.clone()));
    }
    require_unactivated(dir)?;
    let inputs = Archive::load(dir)?;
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
    budget::publish_ledger(dir, &config)?;
    finish_activation(dir, &config, Some(&saved))?;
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

    const BUDGET: &str = "search-credits.json";
    const OLD: &str = r#"{"policy":"free-only","providers":{"exa":{"allowance":10,"period":"once","paid":false,"spent":2,"declared_at_epoch_secs":22,"spent_period_key":"once:22","builtin":true}}}"#;
    const HEALTH: &str = r#"{"brave":{"key_fingerprint":"01abcdef23456789","budget":{"remaining":0,"limit":10,"source":"header","observed_at_epoch_secs":100}}}"#;

    #[test]
    fn interrupted_backup_then_activation_then_repeated_upgrade_preserves_new_activity() {
        for stage in ["write", "flush", "rename", "directory"] {
            let state = TempStateDir::new();
            let dir = state.path();
            state.write_private_file(LEGACY, OLD);
            state.write_private_file(STATE, HEALTH);
            let receipt = state.write_private_file("evidence/archive/projection.md", "identical");
            assert_eq!(migrate(dir, false).unwrap().status, "ready");
            assert!(!state.join(ARCHIVE).exists());
            crate::fs_private::fail_next_atomic_write_at(stage);
            assert!(migrate(dir, true).is_err());
            assert_eq!(std::fs::read(state.join(LEGACY)).unwrap(), OLD.as_bytes());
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
            assert!(!exa.free && !exa.paid && exa.origin == GrantOrigin::Declared);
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
    fn a_maybe_overwritten_exa_grant_requires_a_new_amount_and_period() {
        use crate::search::{BudgetStanding, ConcreteProvider};
        use budget::{AllowancePeriod, BudgetDeclaration};
        for (amount, builtin, ambiguous) in [
            (2500, true, true),
            (1428, true, true),
            (25, true, false),
            (2500, false, false),
        ] {
            let input = serde_json::json!({"providers": {"exa": {
                "period":"monthly", "allowance":amount, "builtin":builtin, "spent":2,
                "spent_period_key":"2026-12", "declared_at_epoch_secs":22, "paid":false
            }}});
            let state = TempStateDir::new();
            let dir = state.path();
            state.write_private_file(LEGACY, input.to_string());
            for activate in [false, true, true] {
                let info = migrate(dir, activate).unwrap();
                assert_eq!(info.needs_redeclaration.contains(&"exa".into()), ambiguous);
                assert_eq!(info.to_string().contains("redeclare"), ambiguous);
            }
            let inspect = || {
                let config = budget::read_budget_config_strict(dir).unwrap();
                config
                    .view(
                        ConcreteProvider::Exa,
                        Some("01abcdef23456789"),
                        1,
                        1_798_675_200,
                    )
                    .1
                    .unwrap()
            };
            budget::declare_user_budget(dir, "exa", BudgetDeclaration::Paid(false)).unwrap();
            let before = inspect();
            assert_eq!(before.spent, 2);
            if ambiguous {
                assert_eq!(before.remaining, Some(0));
                assert_eq!(before.standing, BudgetStanding::Exhausted);
                assert_eq!(before.cycle_end_epoch_secs, None);
            } else {
                assert_eq!(before.remaining, Some(amount - 2));
            }
            let grant = BudgetDeclaration::Allowance {
                credits: 8,
                period: AllowancePeriod::Once,
            };
            budget::declare_user_budgets(dir, "exa", &[grant, BudgetDeclaration::Paid(false)])
                .unwrap();
            assert!(migrate(dir, false).unwrap().needs_redeclaration.is_empty());
            assert_eq!(inspect().remaining, Some(8));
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
    fn retirement_changes_only_the_known_economic_fields() {
        let health = HEALTH.replace(
            r#""budget":"#,
            r#""future":[ 1.23e-5, 1208925819614629174706299 ],"budget":"#,
        );
        let input = Archive {
            budget: None,
            health: Some(health),
        };
        let retired = input.retired_health().unwrap().unwrap();
        assert!(retired.contains("[ 1.23e-5, 1208925819614629174706299 ]"));
        assert!(!retired.contains("budget"));
    }

    #[test]
    fn health_only_activation_cannot_silently_discard_old_writer_updates() {
        for legacy in [false, true] {
            let state = TempStateDir::new();
            let dir = state.path();
            if legacy {
                state.write_private_file(LEGACY, OLD);
            }
            let initial = HEALTH.replace(r#""remaining":0"#, r#""remaining":10"#);
            state.write_private_file(STATE, &initial);
            let inputs = Archive::load(dir).unwrap();
            let saved = serde_json::to_vec(&inputs).unwrap();
            state.write_private_file(ARCHIVE, &saved);
            let mut config = inputs.convert().unwrap();
            config.migrated_from = Some(crate::sha256_hex(&saved));
            budget::publish_ledger(dir, &config).unwrap();
            if legacy {
                std::fs::remove_file(state.join(LEGACY)).unwrap();
            }
            let live = std::fs::read(state.join(BUDGET)).unwrap();
            for sealed in [false, true] {
                state.write_private_file(STATE, HEALTH);
                assert!(migrate(dir, true).is_err());
                assert!(budget::read_budget_config_strict(dir).is_err());
                assert!(super::super::clear_search_state(dir).is_err());
                assert_eq!(std::fs::read(state.join(STATE)).unwrap(), HEALTH.as_bytes());
                assert_eq!(std::fs::read(state.join(BUDGET)).unwrap(), live);
                assert_eq!(state.join(ACTIVATED).exists(), sealed);
                if !sealed {
                    state.write_private_file(STATE, &initial);
                    assert_eq!(migrate(dir, true).unwrap().status, "current");
                    // A crash after scrubbing, before sealing, must resume.
                    std::fs::remove_file(state.join(ACTIVATED)).unwrap();
                    assert_eq!(migrate(dir, true).unwrap().status, "current");
                    assert!(!has_reports(dir).unwrap());
                    let retained: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(state.join(STATE)).unwrap()).unwrap();
                    assert_eq!(retained["brave"]["key_fingerprint"], "01abcdef23456789");
                }
            }
        }
    }

    #[test]
    fn restoring_a_private_backup_is_required_before_resume() {
        use std::os::unix::fs::PermissionsExt;
        let state = TempStateDir::new();
        let dir = state.path();
        state.write_private_file(LEGACY, OLD);
        let backup = state.write_private_file(
            ARCHIVE,
            serde_json::to_vec(&Archive::load(dir).unwrap()).unwrap(),
        );
        std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(migrate(dir, true).is_err());
        assert_eq!(std::fs::read(state.join(LEGACY)).unwrap(), OLD.as_bytes());
        std::fs::set_permissions(backup, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(migrate(dir, true).unwrap().status, "activated");
        // Invalid bytes cannot prove absence of concurrent old reports.
        // A verified advisory-only reset does not block the active ledger.
        state.write_private_file(STATE, [0xff]);
        assert!(migrate(dir, true).is_err());
        assert!(super::super::clear_search_state(dir).is_err());
        assert_eq!(std::fs::read(state.join(STATE)).unwrap(), [0xff]);
        state.write_private_file(STATE, "{}");
        assert_eq!(migrate(dir, true).unwrap().status, "current");
    }

    #[test]
    fn resume_refuses_invalid_ledgers_and_changed_unretired_inputs() {
        let state = TempStateDir::new();
        let dir = state.path();
        state.write_private_file(LEGACY, OLD);
        let inputs = Archive::load(dir).unwrap();
        let bytes = serde_json::to_vec(&inputs).unwrap();
        state.write_private_file(ARCHIVE, &bytes);
        for broken in [b"".as_slice(), OLD.as_bytes(), br#"{"version":3}"#] {
            state.write_private_file(BUDGET, broken);
            assert!(migrate(dir, true).is_err());
            assert_eq!(std::fs::read(state.join(BUDGET)).unwrap(), broken);
        }
        let mut config = inputs.convert().unwrap();
        config.migrated_from = Some(crate::sha256_hex(&bytes));
        budget::publish_ledger(dir, &config).unwrap();
        let changed = OLD.replace("10", "12");
        state.write_private_file(LEGACY, changed.as_bytes());
        assert!(migrate(dir, true).is_err());
        assert!(budget::read_budget_config_strict(dir).is_err());
        assert_eq!(
            std::fs::read(state.join(LEGACY)).unwrap(),
            changed.as_bytes()
        );
        assert!(!state.join(ACTIVATED).exists());
        state.write_private_file(LEGACY, OLD);
        assert_eq!(migrate(dir, true).unwrap().status, "current");
        assert_eq!(budget::read_budget_config_strict(dir).unwrap(), config);
        assert!(!state.join(LEGACY).exists());
    }

    #[test]
    fn exact_pre_upgrade_rollback_does_not_restart_a_conversion() {
        for fresh in [true, false] {
            let state = TempStateDir::new();
            let dir = state.path();
            if !fresh {
                state.write_private_file(LEGACY, OLD);
                assert_eq!(migrate(dir, true).unwrap().status, "activated");
            }
            budget::set_saved_policy(dir, BudgetPolicy::FreeOnly).unwrap();
            let live = std::fs::read(state.join(BUDGET)).unwrap();
            let seal = std::fs::read(state.join(ACTIVATED)).unwrap();
            assert_eq!(seal.len(), if fresh { 5 } else { 64 });
            for _ in 0..2 {
                state.write_private_file(BUDGET, &live);
                state.write_private_file(LEGACY, OLD);
                assert!(migrate(dir, false).is_err());
                assert!(migrate(dir, true).is_err());
                assert_eq!(std::fs::read(state.join(LEGACY)).unwrap(), OLD.as_bytes());
                assert!(budget::read_budget_config_strict(dir).is_err());
                assert_eq!(std::fs::read(state.join(BUDGET)).unwrap(), live);
                std::fs::remove_file(state.join(LEGACY)).unwrap();
                assert_eq!(migrate(dir, true).unwrap().status, "current");
                std::fs::remove_file(state.join(BUDGET)).unwrap();
                assert!(budget::read_budget_config_strict(dir).is_err());
                assert!(migrate(dir, true).is_err());
                assert!(!state.join(BUDGET).exists());
                assert_eq!(std::fs::read(state.join(ACTIVATED)).unwrap(), seal);
            }
            state.write_private_file(BUDGET, &live);
            assert_eq!(migrate(dir, true).unwrap().status, "current");
            assert_eq!(std::fs::read(state.join(BUDGET)).unwrap(), live);
            state.write_private_file(ACTIVATED, b"wrong");
            assert!(budget::set_saved_policy(dir, BudgetPolicy::Ignore).is_err());
            assert!(migrate(dir, true).is_err());
            assert_eq!(std::fs::read(state.join(BUDGET)).unwrap(), live);
        }
    }

    #[test]
    fn an_interrupted_format_receipt_can_only_seal_the_current_ledger() {
        for stage in ["write", "flush", "rename", "directory"] {
            let state = TempStateDir::new();
            let dir = state.path();
            state.write_private_file(LEGACY, OLD);
            migrate(dir, true).unwrap();
            budget::set_saved_policy(dir, BudgetPolicy::Balanced).unwrap();
            let live = std::fs::read(state.join(BUDGET)).unwrap();
            std::fs::remove_file(state.join(ACTIVATED)).unwrap();
            assert_eq!(migrate(dir, false).unwrap().status, "resume");
            crate::fs_private::fail_next_atomic_write_at(stage);
            assert!(migrate(dir, true).is_err());
            for _ in 0..2 {
                assert_eq!(migrate(dir, true).unwrap().status, "current");
                assert_eq!(std::fs::read(state.join(BUDGET)).unwrap(), live);
                assert_eq!(budget::saved_policy(dir).unwrap(), BudgetPolicy::Balanced);
            }
        }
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
            state.write_private_file(LEGACY, raw);
            assert!(migrate(dir, true).is_err());
            assert_eq!(std::fs::read(state.join(LEGACY)).unwrap(), raw.as_bytes());
            assert!(!state.join(ARCHIVE).exists());
        }
        state.write_private_file(LEGACY, OLD);
        let _held = crate::fs_private::acquire_private_lock(&state.join(LOCK_FILE_NAME)).unwrap();
        assert!(migrate(dir, true).is_err());
        assert!(!state.join(ARCHIVE).exists());
    }
}
