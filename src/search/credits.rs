//! Authoritative search accounting. Each mutation replaces one bounded private
//! document under the same lock as grants and policy. Health, statistics and
//! fusion outcomes never settle credits.
use super::budget::{
    self, read_budget_config_strict, save_budget_config, AllowancePeriod, BudgetConfig,
    BudgetPolicy, BudgetSnapshot, BudgetStanding, BudgetStatus, GrantOrigin,
};
use super::state::{now_epoch_secs, ProviderHealthEntry, LOCK_FILE_NAME};
use super::ConcreteProvider;
use crate::fs_private::{
    acquire_private_lock, acquire_private_lock_shared, ensure_private_dir,
    try_acquire_private_lock, HeldLock,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_PENDING: usize = 512;
const MAX_ACCOUNTS: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Book {
    next_id: u64,
    #[serde(deserialize_with = "budget::unique_map")]
    accounts: BTreeMap<String, Accounts>,
    #[serde(deserialize_with = "budget::unique_map")]
    pending: BTreeMap<u64, Hold>,
    /// Keys are provider/YYYY-MM. Keep the latest closed period plus any
    /// older periods still referenced by the bounded set of attempts.
    #[serde(
        default,
        deserialize_with = "budget::unique_map",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    closed: BTreeMap<String, ClosedMonth>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClosedMonth {
    spent: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
struct Accounts(#[serde(deserialize_with = "budget::unique_map")] BTreeMap<String, Account>);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Account {
    confirmed: u64,
    #[serde(deserialize_with = "required_report")]
    report: Option<BudgetSnapshot>,
    revision: u64,
}

fn required_report<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> std::result::Result<Option<BudgetSnapshot>, D::Error> {
    Ok(Option::<budget::Record<BudgetSnapshot>>::deserialize(decoder)?.map(|v| v.0))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hold {
    provider: String,
    key: String,
    cost: u64,
    started: u64,
    /// The user's grant is shared across credential rotations.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    grant: Option<String>,
    /// The provider's balance belongs to this credential only.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    report_end: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    expires: Option<u64>,
    confirmed_at_start: u64,
    /// Quota evidence constrains routing but does not prove non-billing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    quota_denied: bool,
}

impl Hold {
    fn active(&self, now: u64) -> bool {
        self.expires.is_none_or(|end| now < end)
    }

    fn covers_observation(&self, observed: u64) -> bool {
        // A local UTC grant may have expired before the first provider
        // observation. Only a provider boundary can close that liability.
        self.report_end.is_none_or(|end| observed < end)
    }

    fn overlaps(&self, report: &BudgetSnapshot) -> bool {
        // A subsequent observation can explicitly extend the same cycle.
        (self.covers_observation(report.observed_at_epoch_secs)
            || report
                .cycle_start_epoch_secs
                .is_some_and(|start| start <= self.started))
            && report
                .cycle_end_epoch_secs
                .is_none_or(|end| self.started < end)
    }

    /// The grant and the provider can reset on different dates. An undated
    /// report has no reliable expiry, even when the user grant is monthly.
    fn deadlines(
        &self,
        period: Option<AllowancePeriod>,
        report: Option<&BudgetSnapshot>,
    ) -> (Option<u64>, Option<u64>) {
        let report_end = report
            .and_then(|r| {
                // The request may already belong to the next cycle. Wait
                // for a later observation or settlement before expiring it.
                if r.may_straddle_reset(self.started) {
                    return self.report_end;
                }
                // A dated cycle starting after the attempt is direct evidence
                // that the provider's previous allocation has already ended.
                r.cycle_start_epoch_secs
                    .filter(|start| self.started < *start)
                    .or(r.cycle_end_epoch_secs)
            })
            .map(|end| end.max(self.report_end.unwrap_or_default()));
        let expires = match period {
            Some(AllowancePeriod::Once) => None,
            Some(AllowancePeriod::Monthly) if report.is_none() || report_end.is_some() => Some(
                budget::utc_month_bounds(self.started)
                    .1
                    .max(report_end.unwrap_or_default()),
            ),
            Some(AllowancePeriod::Monthly) => None,
            None => report_end,
        };
        (report_end, expires)
    }

    fn bind_report(&mut self, period: Option<AllowancePeriod>, report: Option<&BudgetSnapshot>) {
        (self.report_end, self.expires) = self.deadlines(period, report);
    }
}

pub(super) fn metered_provider(name: &str) -> Result<ConcreteProvider> {
    ConcreteProvider::ALL
        .iter()
        .copied()
        .find(|p| p.as_str() == name && budget::is_metered(*p))
        .context("unknown or unmetered budget provider")
}

/// Possible charge amounts at the supported search limits. They also
/// bound how many credits an account could have confirmed per attempt.
fn charge_costs(provider: ConcreteProvider) -> Result<(u64, u64)> {
    match provider {
        ConcreteProvider::Brave | ConcreteProvider::Exa => Ok((1, 1)),
        ConcreteProvider::Tavily | ConcreteProvider::Serper => Ok((1, 2)),
        ConcreteProvider::Firecrawl => Ok((2, 4)),
        ConcreteProvider::Parallel => Ok((1, 15)),
        _ => anyhow::bail!("unmetered credit account"),
    }
}

impl Book {
    pub(super) fn report_count(&self) -> usize {
        self.accounts
            .values()
            .flat_map(|m| m.0.values())
            .filter(|a| a.report.is_some())
            .count()
    }

    pub(super) fn limited_providers(&self) -> Vec<String> {
        self.accounts
            .iter()
            .filter(|(_, accounts)| {
                accounts.0.values().any(|a| {
                    a.report
                        .as_ref()
                        .is_some_and(|r| r.source == budget::BudgetSource::Ceiling)
                })
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub(super) fn import_report(
        &mut self,
        name: &str,
        key: &str,
        snapshot: BudgetSnapshot,
    ) -> Result<()> {
        metered_provider(name)?;
        self.account_mut(name, key)?.report = Some(snapshot);
        Ok(())
    }

    fn at_capacity(&self, name: &str) -> bool {
        self.pending.values().filter(|h| h.provider == name).count() >= MAX_PENDING
    }

    /// A new declaration retires the old grant. Do not let even a same-second
    /// re-declaration bind a late attempt to the replacement grant.
    pub(super) fn retire_grant(&mut self, idle: &IdleProvider, now: u64) -> Result<()> {
        let name = idle.provider.as_str();
        ensure!(
            !self
                .pending
                .values()
                .any(|h| h.provider == name && h.active(now)),
            "resolve pending credits before replacing or clearing this allowance \
             (inspect with `pleb auth budget {name} --pending`, then settle with \
             `pleb auth budget {name} --resolve <id> --charged|--uncharged`)"
        );
        self.pending.retain(|_, h| h.provider != name);
        let prefix = format!("{name}/");
        self.closed.retain(|key, _| !key.starts_with(&prefix));
        Ok(())
    }

    fn close_month(&mut self, name: &str, period: &str, cost: u64) {
        if cost > 0 {
            let month = self.closed.entry(format!("{name}/{period}")).or_default();
            month.spent = month.spent.saturating_add(cost);
        }
    }

    fn prune_months(&mut self, name: &str) {
        if self.closed.len() <= 1 {
            return;
        }
        let prefix = format!("{name}/");
        let Some(latest) = self
            .closed
            .keys()
            .rfind(|key| key.starts_with(&prefix))
            .cloned()
        else {
            return;
        };
        let referenced: BTreeSet<_> = self
            .pending
            .values()
            .filter(|h| h.provider == name)
            .filter_map(|h| h.grant.as_deref())
            .collect();
        self.closed.retain(|key, _| {
            key == &latest
                || key
                    .strip_prefix(&prefix)
                    .is_none_or(|period| referenced.contains(period))
        });
    }

    pub(super) fn report(&self, name: &str, key: &str) -> Option<&BudgetSnapshot> {
        self.account(name, key)?.report.as_ref()
    }

    fn account(&self, name: &str, key: &str) -> Option<&Account> {
        self.accounts.get(name)?.0.get(key)
    }

    fn account_mut(&mut self, name: &str, key: &str) -> Result<&mut Account> {
        let Accounts(accounts) = self.accounts.entry(name.to_owned()).or_default();
        ensure!(
            accounts.len() < MAX_ACCOUNTS || accounts.contains_key(key),
            "search credit account limit reached for {name}"
        );
        Ok(accounts.entry(key.to_owned()).or_default())
    }
}

pub(super) const YEAR_10000: u64 = 253_402_300_800;

fn lower_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn valid_month(period: &str) -> bool {
    period.len() == 7
        && period >= "1970-01"
        && crate::calendar::is_iso_date(&format!("{period}-01"))
}

fn valid_period(u: &budget::UserBudget) -> bool {
    if u.spent_period_key.is_empty() {
        return u.spent == 0;
    }
    match (u.allowance, u.period) {
        (Some(_), Some(AllowancePeriod::Monthly)) => valid_month(&u.spent_period_key),
        (Some(_), Some(AllowancePeriod::Once)) => u.spent_period_key == u.period_key(0),
        _ => false,
    }
}

fn valid_hold(
    h: &Hold,
    grant: Option<&budget::UserBudget>,
    report: Option<&BudgetSnapshot>,
) -> bool {
    if h.started >= YEAR_10000
        || (h.report_end.is_some() && report.is_none())
        || h.report_end
            .is_some_and(|t| t <= h.started || t > YEAR_10000)
        || h.grant != grant.map(|u| u.period_key(h.started))
    {
        return false;
    }
    let period = grant.and_then(|u| u.period);
    if report.is_none_or(|r| h.overlaps(r)) {
        return (h.report_end, h.expires) == h.deadlines(period, report);
    }
    // The active report belongs to another period. Check the dates against
    // the original grant without binding an old attempt to the newer cycle.
    match period {
        Some(AllowancePeriod::Once) => h.expires.is_none(),
        Some(AllowancePeriod::Monthly) => {
            let end = budget::utc_month_bounds(h.started).1;
            // A report without a known end must not expire at the UTC boundary.
            h.expires == Some(end.max(h.report_end.unwrap_or_default()))
                || (h.report_end.is_none() && h.expires.is_none())
        }
        None => h.expires == h.report_end,
    }
}

impl BudgetConfig {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.migrated_from
                .as_deref()
                .is_none_or(|s| lower_hex(s, 64)),
            "invalid migration receipt"
        );
        for (name, u) in &self.providers {
            let provider = metered_provider(name)?;
            let provenance = match u.origin {
                GrantOrigin::Declared => {
                    u.allowance.is_some() == u.period.is_some()
                        && u.allowance.is_some() == (u.declared_at_epoch_secs != 0)
                }
                GrantOrigin::Builtin => {
                    u.declared_at_epoch_secs == 0
                        && budget::default_budget(provider).is_some_and(|d| {
                            d.period == u.period && d.allowance.is_some() == u.allowance.is_some()
                        })
                }
                GrantOrigin::NeedsRedeclaration => {
                    provider == ConcreteProvider::Exa
                        && u.declared_at_epoch_secs != 0
                        && u.period == Some(AllowancePeriod::Monthly)
                        && u.allowance.is_some()
                }
            };
            ensure!(
                !(u.free && u.paid)
                    && provenance
                    && u.declared_at_epoch_secs < YEAR_10000
                    && valid_period(u),
                "invalid declaration for {name}"
            );
        }
        // The account counters start at zero on migration, independently
        // from a user's earlier spend. Each attempt can be in only one account.
        let mut min_attempts = self.book.pending.len() as u128;
        for (name, Accounts(accounts)) in &self.book.accounts {
            let provider = metered_provider(name)?;
            let (unit, maximum) = charge_costs(provider)?;
            ensure!(accounts.len() <= MAX_ACCOUNTS, "too many credit accounts");
            for (key, a) in accounts {
                ensure!(
                    lower_hex(key, 16) && a.confirmed.is_multiple_of(unit),
                    "invalid credit account"
                );
                min_attempts += u128::from(a.confirmed.div_ceil(maximum));
                if let Some(r) = &a.report {
                    ensure!(r.valid_for(provider), "invalid credit report");
                }
            }
        }
        ensure!(
            min_attempts <= u128::from(self.book.next_id),
            "invalid attempt count"
        );
        let mut closed = BTreeMap::new();
        for (id, month) in &self.book.closed {
            let (provider, period) = id.split_once('/').context("invalid closed month")?;
            let count = closed.entry(provider).or_insert(0);
            *count += 1;
            ensure!(
                *count <= MAX_PENDING + 1
                    && valid_month(period)
                    && month.spent > 0
                    && self
                        .providers
                        .get(provider)
                        .is_some_and(|u| u.period == Some(AllowancePeriod::Monthly)
                            && period < u.spent_period_key.as_str()),
                "invalid closed grant"
            );
        }
        let mut counts = BTreeMap::new();
        let mut totals = BTreeMap::new();
        for (&id, h) in &self.book.pending {
            let count = counts.entry(&h.provider).or_insert(0);
            *count += 1;
            let a = self
                .book
                .account(&h.provider, &h.key)
                .context("missing credit account")?;
            let (unit, maximum) = charge_costs(metered_provider(&h.provider)?)?;
            ensure!(
                *count <= MAX_PENDING
                    && id > 0
                    && id <= self.book.next_id
                    && (unit..=maximum).contains(&h.cost)
                    && h.cost.is_multiple_of(unit)
                    && h.confirmed_at_start.is_multiple_of(unit)
                    && h.confirmed_at_start.div_ceil(maximum) < id
                    && h.confirmed_at_start <= a.confirmed
                    && valid_hold(
                        h,
                        self.providers
                            .get(&h.provider)
                            .filter(|u| u.allowance.is_some()),
                        a.report.as_ref()
                    ),
                "invalid credit reservation"
            );
            // Validate the prospective write before it authorizes dispatch.
            // Every pending hold must still fit if all of them settle.
            let (confirmed, revision) = totals
                .entry((&h.provider, &h.key))
                .or_insert((a.confirmed, a.revision));
            *confirmed = confirmed
                .checked_add(h.cost)
                .context("credit counter exhausted")?;
            if !h.quota_denied {
                *revision = revision
                    .checked_add(1)
                    .context("report revision exhausted")?;
            }
        }
        Ok(())
    }

    /// Apply holds separately to each constraint before selecting the tighter
    /// one. A hold can span two different resets or a key rotation.
    pub(super) fn view(
        &self,
        p: ConcreteProvider,
        key: Option<&str>,
        cost: u64,
        now: u64,
    ) -> (BudgetStanding, Option<BudgetStatus>) {
        if !budget::is_metered(p) {
            return (BudgetStanding::Unmetered, None);
        }
        let name = p.as_str();
        let mut user = self.providers.get(name).cloned();
        if key.is_some()
            && user
                .as_ref()
                .is_none_or(|u| u.origin == GrantOrigin::Builtin)
        {
            if let Some(default) = budget::default_budget(p) {
                let u = user.get_or_insert_with(|| default.clone());
                u.allowance = default.allowance;
                u.period = default.period;
            }
        }
        let account = key.and_then(|k| self.book.account(name, k));
        let mut report = account.and_then(|a| a.report.clone());
        let mut reserved = 0;
        let grant = user
            .as_ref()
            .filter(|u| u.allowance.is_some())
            .map(|u| u.period_key(now));
        let spent = match &user {
            Some(u) if grant.is_some() => {
                if u.spent_period_key == u.period_key(now) {
                    u.spent
                } else {
                    0
                }
            }
            _ => account.map_or(0, |a| a.confirmed),
        };
        for h in self
            .book
            .pending
            .values()
            .filter(|h| h.provider == name && h.active(now))
        {
            reserved += h.cost;
            if grant.is_some() && h.grant == grant {
                if let Some(u) = user.as_mut() {
                    u.record_spend(h.cost, now);
                }
            }
            if key == Some(h.key.as_str()) && h.report_end.is_none_or(|end| now < end) {
                if let Some(s) = report.as_mut() {
                    s.remaining = s.remaining.saturating_sub(h.cost);
                }
            }
        }
        let facts = ProviderHealthEntry {
            budget: report,
            ..Default::default()
        };
        let (standing, mut status) =
            budget::evaluate(p, Some(&facts), user.as_ref(), key, cost, now);
        if reserved > 0 || spent > 0 {
            status.get_or_insert(BudgetStatus {
                standing,
                balance_known: false,
                remaining: None,
                limit: None,
                cycle_end_epoch_secs: None,
                source: None,
                observed_at_epoch_secs: None,
                paid: false,
                free: false,
                spent,
                reserved,
            });
        }
        if let Some(s) = status.as_mut() {
            s.spent = spent;
            s.reserved = reserved;
        }
        (standing, status)
    }

    fn reserve(
        &mut self,
        p: ConcreteProvider,
        key: &str,
        cost: u64,
        policy: Option<BudgetPolicy>,
        now: u64,
    ) -> Result<u64> {
        let name = p.as_str();
        budget::apply_default_budget(&mut self.providers, p);
        let policy = policy.or(self.policy).unwrap_or_default();
        let (standing, status) = self.view(p, Some(key), cost, now);
        ensure!(
            policy == BudgetPolicy::Ignore || standing != BudgetStanding::Exhausted,
            "budget exhausted or reserved for {name}"
        );
        if policy == BudgetPolicy::FreeOnly {
            if let Some(reason) = budget::free_refusal(status.as_ref(), false) {
                anyhow::bail!("{reason}");
            }
        }
        ensure!(
            !self.book.at_capacity(name),
            "pending credit limit reached. Inspect pleb auth budget {name} --pending"
        );
        let acct = self.book.account_mut(name, key)?;
        let report = acct
            .report
            .as_ref()
            .filter(|r| r.cycle_end_epoch_secs.is_none_or(|e| now < e));
        let user = self.providers.get(name).filter(|u| u.allowance.is_some());
        let mut hold = Hold {
            provider: name.to_string(),
            key: key.to_owned(),
            cost,
            started: now,
            report_end: None,
            expires: None,
            grant: user.map(|u| u.period_key(now)),
            confirmed_at_start: acct.confirmed,
            quota_denied: false,
        };
        hold.bind_report(user.and_then(|u| u.period), report);
        let id = self
            .book
            .next_id
            .checked_add(1)
            .context("credit attempt IDs exhausted")?;
        self.book.next_id = id;
        self.book.pending.insert(id, hold);
        Ok(id)
    }

    /// Absence is a completed attempt. An atomic replacement both removes
    /// the hold and charges its original grant. There is no sparse watermark.
    fn settle(&mut self, id: u64, resolution: Resolution) -> Result<bool> {
        if matches!(resolution, Resolution::QuotaDenied) {
            let Some(h) = self.book.pending.get_mut(&id) else {
                return Ok(false);
            };
            if h.quota_denied {
                return Ok(false);
            }
            h.quota_denied = true;
            let account = self
                .book
                .accounts
                .get_mut(&h.provider)
                .and_then(|accounts| accounts.0.get_mut(&h.key))
                .context("missing credit account")?;
            if let Some(report) = &mut account.report {
                if !h.covers_observation(report.observed_at_epoch_secs) {
                    // A late denial from a closed period cannot exhaust its successor.
                    return Ok(true);
                }
                report.remaining = 0;
            }
            // Even with no previous report, an overlapping refresh cannot
            // establish headroom after an exhaustion response.
            account.revision = account
                .revision
                .checked_add(1)
                .context("report revision exhausted")?;
            return Ok(true);
        }
        let Some(h) = self.book.pending.remove(&id) else {
            return Ok(false);
        };
        if let Resolution::Charged(observed) = resolution {
            if let Some(u) = self.providers.get_mut(&h.provider) {
                if let Some(grant) = &h.grant {
                    if u.period == Some(AllowancePeriod::Monthly) {
                        match grant.cmp(&u.spent_period_key) {
                            std::cmp::Ordering::Less => {
                                self.book.close_month(&h.provider, grant, h.cost)
                            }
                            std::cmp::Ordering::Greater => {
                                self.book
                                    .close_month(&h.provider, &u.spent_period_key, u.spent)
                            }
                            std::cmp::Ordering::Equal => {}
                        }
                    }
                    u.record_spend(h.cost, h.started);
                }
            }
            let a = self.book.account_mut(&h.provider, &h.key)?;
            let overlap = a.confirmed.saturating_sub(h.confirmed_at_start);
            a.confirmed = a
                .confirmed
                .checked_add(h.cost)
                .context("credit counter exhausted")?;
            if let Some(report) = &mut a.report {
                if h.covers_observation(report.observed_at_epoch_secs) {
                    report.remaining = report.remaining.saturating_sub(h.cost);
                }
            }
            if let Some(mut fresh) = observed.filter(|fresh| {
                h.covers_observation(fresh.observed_at_epoch_secs)
                    && a.report.as_ref().is_none_or(|old| {
                        old.observed_at_epoch_secs <= fresh.observed_at_epoch_secs
                    })
            }) {
                // A late header can reduce available credits. It cannot
                // restore a credit debited by an overlapping completion.
                fresh.remaining = fresh.remaining.saturating_sub(overlap);
                if let Some(old) = &a.report {
                    if old.source != budget::BudgetSource::Ceiling
                        && old
                            .cycle_end_epoch_secs
                            .is_none_or(|e| fresh.observed_at_epoch_secs < e)
                    {
                        fresh.remaining = fresh.remaining.min(old.remaining);
                        fresh.cycle_end_epoch_secs =
                            old.cycle_end_epoch_secs.max(fresh.cycle_end_epoch_secs);
                    }
                }
                self.replace_report(&h.provider, &h.key, fresh)?;
            }
        }
        self.book.prune_months(&h.provider);
        Ok(true)
    }

    fn replace_report(&mut self, provider: &str, key: &str, report: BudgetSnapshot) -> Result<()> {
        let period = self
            .providers
            .get(provider)
            .filter(|u| u.allowance.is_some())
            .and_then(|u| u.period);
        for h in self
            .book
            .pending
            .values_mut()
            .filter(|h| h.provider == provider && h.key == key && h.overlaps(&report))
        {
            // A provider's first observation can arrive after a reservation.
            // Bind every overlapping hold before publishing the balance.
            h.bind_report(period, Some(&report));
        }
        let account = self.book.account_mut(provider, key)?;
        account.report = Some(report);
        account.revision = account
            .revision
            .checked_add(1)
            .context("report revision exhausted")?;
        Ok(())
    }

    pub(super) fn fence(&self, p: ConcreteProvider, key: &str) -> RefreshFence {
        self.book
            .account(p.as_str(), key)
            .map_or_else(Default::default, |a| RefreshFence {
                confirmed: a.confirmed,
                revision: a.revision,
            })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct RefreshFence {
    confirmed: u64,
    revision: u64,
}

/// The caller holds search-state.lock and has validated key and generation.
/// Reports never remove pending attempts, even when the response is newer.
pub(super) fn record_report_locked(
    dir: &Path,
    p: ConcreteProvider,
    key: &str,
    at_start: RefreshFence,
    mut report: BudgetSnapshot,
) -> Result<()> {
    let mut config = read_budget_config_strict(dir)?;
    let account = config.book.account_mut(p.as_str(), key)?;
    if at_start.revision != account.revision
        || account
            .report
            .as_ref()
            .is_some_and(|old| old.observed_at_epoch_secs > report.observed_at_epoch_secs)
    {
        return Ok(());
    }
    let overlap = account
        .confirmed
        .checked_sub(at_start.confirmed)
        .context("credit account changed")?;
    report.remaining = report.remaining.saturating_sub(overlap);
    // A partial refresh can tighten a known ceiling. It cannot revive
    // locally spent credits or erase an earlier, tighter restriction.
    if report.source == budget::BudgetSource::Ceiling {
        if let Some(previous) = &account.report {
            report.remaining = report.remaining.min(previous.remaining);
        }
    }
    config.replace_report(p.as_str(), key, report)?;
    save_budget_config(dir, &config)
}

enum Resolution {
    Charged(Option<BudgetSnapshot>),
    QuotaDenied,
    Uncharged,
}

fn lease_path(dir: &Path, provider: &str) -> PathBuf {
    dir.join(format!("search-attempts-{provider}.lock"))
}

/// Expiry ends the constraint on a new grant, not the lifetime of a
/// request. Removing unsettled IDs requires proof no sender can still
/// deliver their outcomes. Take this lock before the ledger lock.
pub(super) struct IdleProvider {
    provider: ConcreteProvider,
    _exclusive: HeldLock,
}

impl IdleProvider {
    pub(super) fn acquire(dir: &Path, provider: ConcreteProvider) -> Result<Self> {
        let _exclusive = try_acquire_private_lock(&lease_path(dir, provider.as_str()))?.context(
            "search in progress. Wait until the provider is idle before changing credits",
        )?;
        Ok(Self {
            provider,
            _exclusive,
        })
    }

    fn reclaim_expired(&self, dir: &Path, now: u64) -> Result<()> {
        let _lock = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;
        let mut config = read_budget_config_strict(dir)?;
        let name = self.provider.as_str();
        if config.book.at_capacity(name) {
            config
                .book
                .pending
                .retain(|_, h| h.provider != name || h.active(now));
            ensure!(
                !config.book.at_capacity(name),
                "pending credit limit reached. Inspect pleb auth budget {name} --pending"
            );
            config.book.prune_months(name);
            save_budget_config(dir, &config)?;
        }
        Ok(())
    }
}

fn admission_state(
    dir: &Path,
    provider: ConcreteProvider,
    now: u64,
) -> Result<(HeldLock, HeldLock, BudgetConfig)> {
    let open = || -> Result<_> {
        let activity = acquire_private_lock_shared(&lease_path(dir, provider.as_str()))?;
        let lock = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;
        Ok((activity, lock, read_budget_config_strict(dir)?))
    };
    let state = open()?;
    if !state.2.book.at_capacity(provider.as_str()) {
        return Ok(state);
    }
    // No lock upgrade or waiting on another sender while holding the
    // ledger. Re-read after compaction and recheck capacity in reserve.
    drop(state);
    IdleProvider::acquire(dir, provider)?.reclaim_expired(dir, now)?;
    open()
}

/// Take the same locks in the same order as reservation and correction.
/// A charged call need not hold search-state.lock while awaiting a response.
pub(super) fn drain_attempts(dir: &Path) -> Result<Vec<HeldLock>> {
    ConcreteProvider::ALL
        .iter()
        .copied()
        .filter(|p| budget::is_metered(*p))
        .map(|p| {
            try_acquire_private_lock(&lease_path(dir, p.as_str()))?
                .context("a metered request is active. Drain writers and retry")
        })
        .collect()
}

struct Lease {
    dir: PathBuf,
    id: u64,
    _activity: HeldLock,
    _work: crate::runtime::BackgroundWorkGuard,
}

impl Lease {
    fn settle(self, resolution: Resolution) -> Result<()> {
        let _lock = acquire_private_lock(&self.dir.join(LOCK_FILE_NAME))?;
        let mut config = read_budget_config_strict(&self.dir)?;
        if config.settle(self.id, resolution)? {
            save_budget_config(&self.dir, &config)?;
        }
        Ok(())
    }
}

/// Keep the marker with the lease from reservation through exchange. The
/// transport sets it before writing provider bytes or handing work to IPC.
/// Dropping the future during admission, DNS, TLS or daemon election is
/// known unsent. After a possible write, retain the durable hold.
#[derive(Default)]
struct Reservation {
    lease: Option<Lease>,
    transmitted: AtomicBool,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.transmitted.load(Ordering::Relaxed) {
            return;
        }
        let Some(lease) = self.lease.take() else {
            return;
        };
        let release = move || {
            if let Err(err) = lease.settle(Resolution::Uncharged) {
                crate::log::warn!("failed to release unsent reservation: {err:#}");
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(release);
        } else {
            release();
        }
    }
}

/// Federated queries must determine grace eligibility before waiting on
/// filesystem locks. One completion task per selected provider, at most three.
/// Dropping the waiter detaches these tracked commits without cancelling them.
#[derive(Default)]
pub(super) struct Commits(std::sync::Mutex<Vec<tokio::task::JoinHandle<Result<()>>>>);

impl Commits {
    pub(super) async fn finish(&self) -> Result<()> {
        let handles = std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        for handle in handles {
            handle.await.context("credit settlement worker failed")??;
        }
        Ok(())
    }
}

pub(super) struct Active<'a>(Reservation, Option<&'a Commits>);

impl<'a> Active<'a> {
    pub(super) async fn begin(
        admission: super::providers::Admission<'a>,
        p: ConcreteProvider,
        key: String,
        cost: u64,
    ) -> Result<Self> {
        if !budget::is_metered(p) {
            return Ok(Self(Reservation::default(), None));
        }
        let dir = admission.dir.to_path_buf();
        let policy = admission.policy;
        let check = std::sync::Arc::clone(admission.check);
        let work = admission.work.track();
        let reservation = crate::work::spawn_blocking(move || -> Result<_> {
            ensure_private_dir(&dir)?;
            let (activity, _lock, mut config) = admission_state(&dir, p, now_epoch_secs())?;
            check.under_lock(&dir)?;
            let id = config.reserve(p, &key, cost, policy, now_epoch_secs())?;
            if let Err(e) = save_budget_config(&dir, &config) {
                // Rename may have succeeded before directory sync failed.
                if let Ok(mut reopened) = read_budget_config_strict(&dir) {
                    if reopened.settle(id, Resolution::Uncharged)? {
                        save_budget_config(&dir, &reopened)?;
                    }
                }
                return Err(e);
            }
            check.reserved();
            Ok(Reservation {
                lease: Some(Lease {
                    dir,
                    id,
                    _activity: activity,
                    _work: work,
                }),
                transmitted: AtomicBool::new(false),
            })
        })
        .await
        .context("credit admission worker failed")??;
        Ok(Self(reservation, admission.commits))
    }

    pub(super) fn transmitted(&self) -> &AtomicBool {
        &self.0.transmitted
    }

    async fn finish(mut self, resolution: Resolution) -> Result<()> {
        if let Some(lease) = self.0.lease.take() {
            let task = crate::work::spawn_blocking(move || lease.settle(resolution));
            if let Some(commits) = self.1 {
                commits
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(task);
            } else {
                task.await.context("credit settlement worker failed")??;
            }
        }
        Ok(())
    }

    pub(super) async fn charged(self, report: Option<BudgetSnapshot>) -> Result<()> {
        self.finish(Resolution::Charged(report)).await
    }

    pub(super) async fn quota_denied(self) -> Result<()> {
        self.finish(Resolution::QuotaDenied).await
    }

    pub(super) async fn unsent(self) -> Result<()> {
        self.finish(Resolution::Uncharged).await
    }
}

/// Local inspection deliberately omits key identity, request data and URL.
#[derive(Clone, Debug, Serialize)]
pub struct PendingCredit {
    pub id: u64,
    pub credits: u64,
    pub started_epoch_secs: u64,
    pub expires_epoch_secs: Option<u64>,
}

pub fn pending_credits(dir: &Path, provider: &str) -> Result<Vec<PendingCredit>> {
    metered_provider(provider)?;
    let config = read_budget_config_strict(dir)?;
    let now = now_epoch_secs();
    Ok(config
        .book
        .pending
        .iter()
        .filter(|(_, h)| h.provider == provider && h.active(now))
        .map(|(&id, h)| PendingCredit {
            id,
            credits: h.cost,
            started_epoch_secs: h.started,
            expires_epoch_secs: h.expires,
        })
        .collect())
}

pub fn correct_credit(dir: &Path, provider: &str, id: u64, charged: bool) -> Result<()> {
    let concrete = metered_provider(provider)?;
    ensure_private_dir(dir)?;
    let _lease = IdleProvider::acquire(dir, concrete)?;
    let _lock = acquire_private_lock(&dir.join(LOCK_FILE_NAME))?;
    let mut config = read_budget_config_strict(dir)?;
    let now = now_epoch_secs();
    ensure!(
        config
            .book
            .pending
            .get(&id)
            .is_some_and(|h| h.provider == provider && h.active(now)),
        "no matching unresolved reservation for {provider}"
    );
    config.settle(
        id,
        if charged {
            Resolution::Charged(None)
        } else {
            Resolution::Uncharged
        },
    )?;
    save_budget_config(dir, &config)
}

#[cfg(test)]
mod tests {
    use super::super::budget::{BudgetDeclaration, BudgetSource, UserBudget};
    use super::*;
    use crate::test_state::TempStateDir;

    const P: ConcreteProvider = ConcreteProvider::Tavily;
    const KEY: &str = "feedface00000001";
    const DEC: u64 = 1_798_675_200;
    const JAN: u64 = DEC + 86_400;

    fn allowance(amount: u64, period: AllowancePeriod) -> BudgetConfig {
        let mut config = BudgetConfig::default();
        config.providers.insert(
            P.as_str().into(),
            UserBudget {
                period: Some(period),
                allowance: Some(amount),
                free: true,
                declared_at_epoch_secs: DEC,
                ..Default::default()
            },
        );
        config
    }

    fn reported(amount: u64) -> BudgetSnapshot {
        BudgetSnapshot {
            remaining: amount,
            limit: Some(20),
            cycle_start_epoch_secs: None,
            cycle_end_epoch_secs: None,
            source: BudgetSource::UsageEndpoint,
            observed_at_epoch_secs: DEC,
        }
    }

    fn totals(config: &BudgetConfig, now: u64) -> (Option<u64>, u64, u64) {
        let s = config.view(P, Some(KEY), 1, now).1.unwrap();
        (s.remaining, s.spent, s.reserved)
    }

    #[test]
    fn malformed_financial_state_never_disappears_into_a_default_or_a_duplicate() {
        let dir = TempStateDir::new();
        let mut c = allowance(3, AllowancePeriod::Once);
        let id = c.reserve(P, KEY, 1, None, DEC).unwrap();
        c.settle(id, Resolution::Charged(None)).unwrap();
        c.reserve(P, KEY, 1, None, DEC).unwrap();
        let raw = serde_json::to_string(&c).unwrap();
        assert_eq!(budget::decode_current(raw.as_bytes()).unwrap(), c);
        let mut duplicate = raw.clone();
        let target = format!(r#""{KEY}":"#);
        duplicate.insert_str(
            duplicate.find(&target).unwrap(),
            &format!(r#""{KEY}":{{"confirmed":17,"report":null,"revision":3}},"#),
        );
        for changed in [
            duplicate,
            raw.replace(r#""spent":1,"#, ""),
            raw.replace(r#""policy":null,"#, ""),
            raw.replace(r#""free":true,"#, ""),
            raw.replace(r#""report":null,"#, ""),
            raw.replace(r#""expires":null,"#, ""),
            raw.replace(r#""expires":null"#, &format!(r#""expires":{JAN}"#)),
            raw.replace(r#""report_end":null"#, &format!(r#""report_end":{DEC}"#)),
            raw.replace(r#""cost":1"#, r#""cost":3"#),
            raw.replace(r#""confirmed":1"#, r#""confirmed":7"#),
            raw.replace(r#""revision":0"#, &format!(r#""revision":{}"#, u64::MAX)),
            raw.replace(r#""pending":{"2":"#, r#""pending":{"1":"#),
            raw.replace("once:", "orphan:"),
            raw.replace(KEY, "wrong-identity"),
            raw.replace(
                r#"{"confirmed":1,"report":null,"revision":0}"#,
                "[1,null,0]",
            ),
        ] {
            assert_ne!(changed, raw, "test must alter the wire record");
            dir.write_private_file("search-credits.json", changed.as_bytes());
            assert!(read_budget_config_strict(dir.path()).is_err(), "{changed}");
            assert!(budget::set_saved_policy(dir.path(), BudgetPolicy::Ignore).is_err());
            assert_eq!(
                std::fs::read(dir.join("search-credits.json")).unwrap(),
                changed.as_bytes()
            );
        }
    }

    #[test]
    fn pending_charges_must_still_fit_the_account_after_all_other_holds_settle() {
        let dir = TempStateDir::new();
        let mut c = BudgetConfig::default();
        c.book.next_id = u64::MAX / 2;
        c.book.account_mut(P.as_str(), KEY).unwrap().confirmed = u64::MAX - 2;
        c.reserve(P, KEY, 1, None, DEC).unwrap();
        save_budget_config(dir.path(), &c).unwrap();
        let mut next = c.clone();
        next.reserve(P, KEY, 1, None, DEC).unwrap();
        next.validate().unwrap();
        next.reserve(P, KEY, 1, None, DEC).unwrap();
        assert!(save_budget_config(dir.path(), &next).is_err());
        assert_eq!(read_budget_config_strict(dir.path()).unwrap(), c);

        let mut impossible = BudgetConfig::default();
        impossible.book.next_id = 1;
        impossible
            .book
            .account_mut("firecrawl", KEY)
            .unwrap()
            .confirmed = 1;
        assert!(impossible.validate().is_err());
        impossible
            .book
            .account_mut("firecrawl", KEY)
            .unwrap()
            .confirmed = 4;
        impossible.validate().unwrap();
        impossible.book.account_mut("brave", KEY).unwrap().confirmed = 1;
        assert!(impossible.validate().is_err());
    }

    #[test]
    fn ten_one_time_exa_credits_replace_a_saved_estimate_across_months() {
        let dir = TempStateDir::new();
        let path = dir.path();
        let exa = ConcreteProvider::Exa;
        let mut config = read_budget_config_strict(path).unwrap();
        let id = config.reserve(exa, KEY, 1, None, DEC).unwrap();
        config.settle(id, Resolution::Charged(None)).unwrap();
        save_budget_config(path, &config).unwrap();
        let estimate = &read_budget_config_strict(path).unwrap().providers["exa"];
        assert_eq!(estimate.origin, GrantOrigin::Builtin);
        assert_eq!(estimate.spent, 1);

        let grant = budget::declare_user_budget(
            path,
            "exa",
            BudgetDeclaration::Allowance {
                credits: 10,
                period: AllowancePeriod::Once,
            },
        )
        .unwrap()
        .unwrap();
        let now = grant.declared_at_epoch_secs;
        let later = now + 32 * 86_400;
        for spent in 1..=10 {
            let at = if spent == 1 { now } else { later };
            let mut config = read_budget_config_strict(path).unwrap();
            let id = config.reserve(exa, KEY, 1, None, at).unwrap();
            config.settle(id, Resolution::Charged(None)).unwrap();
            save_budget_config(path, &config).unwrap();

            let mut saved = read_budget_config_strict(path).unwrap();
            let status = saved.view(exa, Some(KEY), 1, later).1.unwrap();
            assert_eq!(status.source, Some(BudgetSource::User));
            assert_eq!(status.remaining, Some(10 - spent));
            assert_eq!(status.spent, spent);
            assert_eq!(saved.providers["exa"].period, Some(AllowancePeriod::Once));
            assert_eq!(saved.reserve(exa, KEY, 1, None, later).is_ok(), spent < 10);
        }
    }

    #[test]
    fn removing_the_estimate_marker_cannot_authorize_free_only() {
        let state = TempStateDir::new();
        budget::declare_user_budget(state.path(), "exa", budget::BudgetDeclaration::Paid(false))
            .unwrap();
        let raw = std::fs::read_to_string(state.join("search-credits.json")).unwrap();
        let config = budget::decode_current(raw.as_bytes()).unwrap();
        assert_eq!(config.providers["exa"].origin, GrantOrigin::Builtin);
        for origin in [None, Some("declared")] {
            let mut wire: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let exa = wire["providers"]["exa"].as_object_mut().unwrap();
            exa.remove("origin");
            if let Some(name) = origin {
                exa.insert("origin".into(), name.into());
            }
            assert!(budget::decode_current(&serde_json::to_vec(&wire).unwrap()).is_err());
        }
    }

    #[test]
    fn an_explicit_grant_cannot_lose_its_amount_while_retaining_a_period() {
        let mut c = allowance(3, AllowancePeriod::Monthly);
        c.providers.get_mut(P.as_str()).unwrap().allowance = None;
        assert!(c.validate().is_err());
        let mut builtin = BudgetConfig::default();
        budget::apply_default_budget(&mut builtin.providers, ConcreteProvider::Serper);
        builtin.validate().unwrap();
    }

    #[test]
    fn an_invalid_period_key_must_not_erase_monthly_spending() {
        let mut c = allowance(1, AllowancePeriod::Monthly);
        let id = c.reserve(P, KEY, 1, None, DEC).unwrap();
        c.settle(id, Resolution::Charged(None)).unwrap();
        for key in ["", "2026-13", "2026-1", "２０２６-12", "1969-12", "once:22"] {
            c.providers.get_mut(P.as_str()).unwrap().spent_period_key = key.to_owned();
            assert!(c.validate().is_err(), "{key}");
        }
    }

    #[test]
    fn a_gap_is_never_compacted_as_if_settled_and_capacity_refuses_new_work() {
        let mut c = allowance(258, AllowancePeriod::Once);
        let id = c.reserve(P, KEY, 1, None, DEC).unwrap();
        for _ in 0..257 {
            let other = c.reserve(P, KEY, 1, None, DEC).unwrap();
            assert!(c.settle(other, Resolution::Charged(None)).unwrap());
        }
        assert_eq!(totals(&c, JAN), (Some(0), 257, 1));
        assert!(c.reserve(P, KEY, 1, None, JAN).is_err());
        assert!(c.settle(id, Resolution::Charged(None)).unwrap());
        assert!(!c.settle(id, Resolution::Charged(None)).unwrap());
        assert_eq!(totals(&c, JAN), (Some(0), 258, 0));
        for _ in 0..MAX_PENDING {
            c.reserve(P, KEY, 2, Some(BudgetPolicy::Ignore), JAN)
                .unwrap();
        }
        let before = c.clone();
        assert!(c
            .reserve(P, KEY, 1, Some(BudgetPolicy::Ignore), JAN)
            .is_err());
        assert_eq!(c, before);
        c.validate().unwrap();
    }

    #[test]
    fn holds_bind_to_the_original_period_and_constrain_both_keys() {
        let mut c = allowance(2, AllowancePeriod::Monthly);
        let old = c.reserve(P, KEY, 2, None, DEC).unwrap();
        assert!(c.reserve(P, "feedface00000002", 1, None, DEC).is_err());
        let new = c.reserve(P, "feedface00000002", 2, None, JAN).unwrap();
        c.settle(new, Resolution::Charged(None)).unwrap();
        c.settle(old, Resolution::Charged(None)).unwrap();
        assert_eq!(totals(&c, JAN), (Some(0), 2, 0));
        let mut c = allowance(2, AllowancePeriod::Monthly);
        c.book.account_mut(P.as_str(), KEY).unwrap().report = Some(reported(10));
        let old = c.reserve(P, KEY, 2, None, DEC).unwrap();
        let new = c.reserve(P, "feedface00000002", 2, None, JAN).unwrap();
        c.settle(new, Resolution::Charged(None)).unwrap();
        c.settle(old, Resolution::Charged(None)).unwrap();
        assert_eq!(totals(&c, JAN), (Some(0), 2, 0));
        assert_eq!(
            c.book
                .account(P.as_str(), KEY)
                .unwrap()
                .report
                .as_ref()
                .unwrap()
                .remaining,
            8
        );
    }

    #[test]
    fn late_monthly_charges_settle_once_against_their_original_grant_even_after_restart() {
        for late_first in [true, false] {
            let mut c = allowance(3, AllowancePeriod::Monthly);
            let early = c.reserve(P, KEY, 1, None, DEC).unwrap();
            c.settle(early, Resolution::Charged(None)).unwrap();
            let late = c.reserve(P, KEY, 2, None, DEC).unwrap();
            let next = c.reserve(P, KEY, 1, None, JAN).unwrap();
            assert_eq!(totals(&c, JAN), (Some(2), 0, 1));
            let order = if late_first {
                [late, next]
            } else {
                [next, late]
            };
            for id in order {
                c = budget::decode_current(&serde_json::to_vec(&c).unwrap()).unwrap();
                assert!(c.settle(id, Resolution::Charged(None)).unwrap());
                assert!(!c.settle(id, Resolution::Charged(None)).unwrap());
            }
            c.validate().unwrap();
            assert_eq!(totals(&c, JAN), (Some(2), 1, 0));
            assert_eq!(c.book.closed["tavily/2026-12"].spent, 3);
            assert_eq!(c.book.account("tavily", KEY).unwrap().confirmed, 4);
        }
    }

    #[test]
    fn a_full_expired_month_yields_capacity_without_evicting_an_active_attempt() {
        let mut c = allowance(MAX_PENDING as u64, AllowancePeriod::Monthly);
        for _ in 0..MAX_PENDING {
            c.reserve(P, KEY, 1, None, DEC).unwrap();
        }
        assert_eq!(totals(&c, JAN), (Some(MAX_PENDING as u64), 0, 0));
        let state = TempStateDir::new();
        let dir = state.path();
        save_budget_config(dir, &c).unwrap();
        let active = acquire_private_lock_shared(&lease_path(dir, P.as_str())).unwrap();
        assert!(admission_state(dir, P, JAN).is_err());
        assert_eq!(read_budget_config_strict(dir).unwrap(), c);
        assert!(c.settle(1, Resolution::Charged(None)).unwrap());
        assert_eq!(c.book.account(P.as_str(), KEY).unwrap().confirmed, 1);
        let survivor = c.reserve(P, KEY, 1, None, JAN).unwrap();
        save_budget_config(dir, &c).unwrap();
        drop(active);
        let (_sender, _lock, mut c) = admission_state(dir, P, JAN).unwrap();
        assert_eq!(c.book.pending.len(), 1);
        assert!(c.book.pending.contains_key(&survivor));
        assert!(c.settle(survivor, Resolution::Uncharged).unwrap());
        assert!(!c.settle(2, Resolution::Charged(None)).unwrap());
        let live = c.reserve(P, KEY, 1, None, JAN).unwrap();
        for _ in 1..MAX_PENDING {
            c.reserve(P, KEY, 1, None, JAN).unwrap();
        }
        assert!(c.book.pending.contains_key(&live));
        assert!(c
            .reserve(P, KEY, 1, Some(BudgetPolicy::Ignore), JAN)
            .is_err());
        assert_eq!(totals(&c, JAN), (Some(0), 0, MAX_PENDING as u64));
        c.validate().unwrap();
    }

    #[test]
    fn replacing_a_grant_cannot_retire_a_late_live_attempt() {
        use budget::{declare_user_budget, BudgetDeclaration};
        let state = TempStateDir::new();
        let dir = state.path();
        let mut config = allowance(10, AllowancePeriod::Monthly);
        let id = config.reserve(P, KEY, 1, None, DEC).unwrap();
        save_budget_config(dir, &config).unwrap();
        let active = acquire_private_lock_shared(&lease_path(dir, P.as_str())).unwrap();
        assert!(!config.book.pending[&id].active(JAN));
        for declaration in [
            BudgetDeclaration::Clear,
            BudgetDeclaration::Allowance {
                credits: 10,
                period: AllowancePeriod::Once,
            },
        ] {
            let error = declare_user_budget(dir, P.as_str(), declaration).unwrap_err();
            assert!(error.to_string().contains("search in progress"));
            assert_eq!(read_budget_config_strict(dir).unwrap(), config);
        }
        // Billing metadata is orthogonal to replacing the grant.
        declare_user_budget(dir, P.as_str(), BudgetDeclaration::Paid(true)).unwrap();
        let mut config = read_budget_config_strict(dir).unwrap();
        assert!(config.settle(id, Resolution::Charged(None)).unwrap());
        save_budget_config(dir, &config).unwrap();
        drop(active);
        declare_user_budget(dir, P.as_str(), BudgetDeclaration::Clear).unwrap();
        let current = read_budget_config_strict(dir).unwrap();
        assert_eq!(current.book.account(P.as_str(), KEY).unwrap().confirmed, 1);
    }

    #[test]
    fn later_completion_and_refresh_cannot_reopen_the_same_two_credits() {
        let dir = TempStateDir::new();
        let mut c = allowance(10, AllowancePeriod::Once);
        c.book.account_mut(P.as_str(), KEY).unwrap().report = Some(reported(2));
        let fence = c.fence(P, KEY);
        let a = c.reserve(P, KEY, 1, None, DEC).unwrap();
        let b = c.reserve(P, KEY, 1, None, DEC).unwrap();
        assert_eq!(totals(&c, DEC), (Some(0), 0, 2));
        c.settle(b, Resolution::Charged(None)).unwrap();
        save_budget_config(dir.path(), &c).unwrap();
        let _lock = acquire_private_lock(&dir.join(LOCK_FILE_NAME)).unwrap();
        for remaining in [2, 20] {
            record_report_locked(dir.path(), P, KEY, fence, reported(remaining)).unwrap();
        }
        let mut c = read_budget_config_strict(dir.path()).unwrap();
        assert_eq!(totals(&c, DEC), (Some(0), 1, 1));
        assert!(c.reserve(P, KEY, 1, None, DEC).is_err());
        for id in [a, b, a, b] {
            c.settle(id, Resolution::Charged(None)).unwrap();
        }
        assert_eq!(totals(&c, JAN), (Some(0), 2, 0));
        assert!(c.reserve(P, KEY, 1, None, JAN + 50 * 86_400).is_err());
    }

    #[test]
    fn a_report_discovered_during_dispatch_binds_its_own_cycle_to_the_hold() {
        for (provider, end, observation) in [
            (P, None, DEC + 1),
            (P, None, JAN + 1),
            (
                ConcreteProvider::Firecrawl,
                Some(JAN + 10 * 86_400),
                DEC + 1,
            ),
            (
                ConcreteProvider::Firecrawl,
                Some(JAN + 10 * 86_400),
                JAN + 1,
            ),
        ] {
            let dir = TempStateDir::new();
            let mut c = allowance(10, AllowancePeriod::Monthly);
            let grant = c.providers.remove(P.as_str()).unwrap();
            c.providers.insert(provider.as_str().into(), grant);
            let fence = c.fence(provider, KEY);
            let id = c.reserve(provider, KEY, 2, None, DEC).unwrap();
            save_budget_config(dir.path(), &c).unwrap();
            let snapshot = BudgetSnapshot {
                cycle_start_epoch_secs: end.map(|_| DEC - 86_400),
                cycle_end_epoch_secs: end,
                observed_at_epoch_secs: observation,
                ..reported(2)
            };
            let _lock = acquire_private_lock(&dir.join(LOCK_FILE_NAME)).unwrap();
            record_report_locked(dir.path(), provider, KEY, fence, snapshot).unwrap();
            let mut c = read_budget_config_strict(dir.path()).unwrap();
            assert_eq!(c.book.pending[&id].expires, end);
            let mut corrupt = c.clone();
            let h = corrupt.book.pending.get_mut(&id).unwrap();
            h.expires = Some(JAN);
            h.report_end = None;
            assert!(corrupt.validate().is_err());
            let view = c.view(provider, Some(KEY), 2, JAN + 1).1.unwrap();
            assert_eq!((view.remaining, view.spent, view.reserved), (Some(0), 0, 2));
            assert!(c.reserve(provider, KEY, 2, None, JAN + 1).is_err());
            if let Some(end) = end {
                let view = c.view(provider, Some(KEY), 2, end).1.unwrap();
                assert_eq!(
                    (view.remaining, view.spent, view.reserved),
                    (Some(10), 0, 0)
                );
            }
            c.settle(id, Resolution::Charged(None)).unwrap();
            let view = c.view(provider, Some(KEY), 2, JAN + 1).1.unwrap();
            assert_eq!((view.remaining, view.spent, view.reserved), (Some(0), 0, 0));
            c.validate().unwrap();
        }
    }

    #[test]
    fn firecrawl_holds_cover_both_sides_of_a_fractional_reset() {
        let p = ConcreteProvider::Firecrawl;
        let dir = TempStateDir::new();
        let cycle = |start, end, now| {
            let body = format!(
                r#"{{"success":true,"data":{{"remainingCredits":4,"billingPeriodStart":"1970-01-01T00:00:{start}.523Z","billingPeriodEnd":"1970-01-01T00:00:{end}.523Z"}}}}"#
            );
            budget::parse_firecrawl_usage(&body, now).unwrap().unwrap()
        };
        let mut c = BudgetConfig::default();
        c.providers.insert(
            p.as_str().into(),
            UserBudget {
                free: true,
                ..Default::default()
            },
        );
        c.replace_report(p.as_str(), KEY, cycle(10, 20, 11))
            .unwrap();
        let first = c
            .reserve(p, KEY, 2, Some(BudgetPolicy::FreeOnly), 19)
            .unwrap();
        assert_eq!(c.book.pending[&first].expires, Some(21));
        let at_reset = c.view(p, Some(KEY), 2, 20).1.unwrap();
        assert_eq!((at_reset.remaining, at_reset.reserved), (Some(2), 2));
        assert!(!at_reset.balance_known);
        assert!(c
            .reserve(p, KEY, 2, Some(BudgetPolicy::FreeOnly), 20)
            .is_err());

        // Balanced can still use the ceiling. A call started at 20.x may
        // be billed to either period, even after reopening the ledger.
        let crossing = c.reserve(p, KEY, 2, None, 20).unwrap();
        assert!(c.reserve(p, KEY, 2, None, 20).is_err());
        save_budget_config(dir.path(), &c).unwrap();
        let mut c = read_budget_config_strict(dir.path()).unwrap();
        assert!(!c.book.pending[&first].active(21));
        assert!(c.book.pending[&crossing].active(21));
        c.replace_report(p.as_str(), KEY, cycle(20, 30, 21))
            .unwrap();
        assert_eq!(c.book.pending[&crossing].expires, Some(31));
        let next = c.view(p, Some(KEY), 2, 21).1.unwrap();
        assert_eq!((next.remaining, next.reserved), (Some(2), 2));
        assert!(next.balance_known);
        c.settle(first, Resolution::Charged(None)).unwrap();
        c.settle(crossing, Resolution::Charged(None)).unwrap();
        assert_eq!(c.view(p, Some(KEY), 2, 21).1.unwrap().remaining, Some(2));
        c.validate().unwrap();
    }

    #[test]
    fn a_provider_boundary_must_be_supported_by_the_observed_cycle() {
        let p = ConcreteProvider::Firecrawl;
        for start in [JAN, DEC - 86_400] {
            for first_report in [true, false] {
                let mut c = allowance(5, AllowancePeriod::Monthly);
                let grant = c.providers.remove(P.as_str()).unwrap();
                c.providers.insert(p.as_str().into(), grant);
                if !first_report {
                    c.replace_report(
                        p.as_str(),
                        KEY,
                        BudgetSnapshot {
                            cycle_start_epoch_secs: Some(DEC - 86_400),
                            cycle_end_epoch_secs: Some(JAN),
                            ..reported(2)
                        },
                    )
                    .unwrap();
                }
                let id = c.reserve(p, KEY, 2, None, DEC).unwrap();
                c.replace_report(
                    p.as_str(),
                    KEY,
                    BudgetSnapshot {
                        cycle_start_epoch_secs: Some(start),
                        cycle_end_epoch_secs: Some(JAN + 86_400),
                        observed_at_epoch_secs: JAN + 1,
                        ..reported(2)
                    },
                )
                .unwrap();
                c.validate().unwrap();
                let remaining = if start == JAN { 2 } else { 0 };
                let view = c.view(p, Some(KEY), 2, JAN + 1).1.unwrap();
                assert_eq!(
                    (view.remaining, view.spent, view.reserved),
                    (Some(remaining), 0, 2 - remaining)
                );
                c.settle(id, Resolution::Charged(None)).unwrap();
                let view = c.view(p, Some(KEY), 2, JAN + 1).1.unwrap();
                assert_eq!(
                    (view.remaining, view.spent, view.reserved),
                    (Some(remaining), 0, 0)
                );
                c.validate().unwrap();
            }
        }
    }

    #[test]
    fn a_new_provider_cycle_releases_only_its_own_constraint() {
        let p = ConcreteProvider::Firecrawl;
        let mut c = allowance(5, AllowancePeriod::Once);
        let grant = c.providers.remove(P.as_str()).unwrap();
        c.providers.insert(p.as_str().into(), grant);
        let id = c.reserve(p, KEY, 2, None, DEC).unwrap();
        let snapshot = BudgetSnapshot {
            cycle_start_epoch_secs: Some(JAN),
            cycle_end_epoch_secs: Some(JAN + 86_400),
            observed_at_epoch_secs: JAN + 1,
            ..reported(2)
        };
        c.replace_report(p.as_str(), KEY, snapshot.clone()).unwrap();
        let view = c.view(p, Some(KEY), 2, JAN + 1).1.unwrap();
        assert_eq!((view.remaining, view.spent, view.reserved), (Some(2), 0, 2));
        c.settle(id, Resolution::Charged(None)).unwrap();
        let view = c.view(p, Some(KEY), 2, JAN + 1).1.unwrap();
        assert_eq!((view.remaining, view.spent, view.reserved), (Some(2), 2, 0));
        assert_eq!(c.book.report(p.as_str(), KEY), Some(&snapshot));
        c.validate().unwrap();
    }

    #[test]
    fn late_brave_headers_from_a_closed_period_cannot_replace_its_successor() {
        let p = ConcreteProvider::Brave;
        let mut c = BudgetConfig::default();
        let header = |amount, at, end| BudgetSnapshot {
            source: BudgetSource::Header,
            observed_at_epoch_secs: at,
            cycle_end_epoch_secs: Some(end),
            ..reported(amount)
        };
        c.book
            .import_report(p.as_str(), KEY, header(2, DEC, JAN))
            .unwrap();
        let late = c.reserve(p, KEY, 1, None, DEC).unwrap();
        let denied = c.reserve(p, KEY, 1, None, DEC).unwrap();
        let next = c.reserve(p, KEY, 1, None, JAN).unwrap();
        let current = header(5, JAN + 1, JAN + 1000);
        c.settle(next, Resolution::Charged(Some(current.clone())))
            .unwrap();
        c.settle(denied, Resolution::QuotaDenied).unwrap();
        c.settle(
            late,
            Resolution::Charged(Some(header(0, JAN + 2, JAN + 2000))),
        )
        .unwrap();
        assert_eq!(c.book.report(p.as_str(), KEY), Some(&current));
        let account = c.book.account(p.as_str(), KEY).unwrap();
        assert_eq!((account.confirmed, account.revision), (2, 1));
        c.validate().unwrap();
    }

    #[test]
    fn quota_denial_fences_an_older_refresh_without_releasing_or_charging_the_attempt() {
        let dir = TempStateDir::new();
        let mut c = allowance(10, AllowancePeriod::Once);
        c.book.account_mut(P.as_str(), KEY).unwrap().report = Some(reported(5));
        let stale = c.fence(P, KEY);
        let id = c.reserve(P, KEY, 1, None, DEC).unwrap();
        assert!(c.settle(id, Resolution::QuotaDenied).unwrap());
        save_budget_config(dir.path(), &c).unwrap();
        let _lock = acquire_private_lock(&dir.join(LOCK_FILE_NAME)).unwrap();
        record_report_locked(dir.path(), P, KEY, stale, reported(5)).unwrap();
        let mut c = read_budget_config_strict(dir.path()).unwrap();
        assert_eq!(totals(&c, DEC), (Some(0), 0, 1));
        assert!(c.reserve(P, KEY, 1, None, DEC).is_err());
        let new = c.fence(P, KEY);
        record_report_locked(dir.path(), P, KEY, new, reported(4)).unwrap();
        let mut c = read_budget_config_strict(dir.path()).unwrap();
        assert!(!c.settle(id, Resolution::QuotaDenied).unwrap());
        assert_eq!(totals(&c, DEC), (Some(3), 0, 1));
        assert!(c.settle(id, Resolution::Uncharged).unwrap());
        assert_eq!(totals(&c, DEC), (Some(4), 0, 0));
    }

    #[test]
    fn interrupt_every_settlement_boundary_reopen_and_replay_twice() {
        for stage in ["write", "flush", "rename", "directory"] {
            let dir = TempStateDir::new();
            let mut c = allowance(2, AllowancePeriod::Once);
            let id = c.reserve(P, KEY, 2, None, DEC).unwrap();
            save_budget_config(dir.path(), &c).unwrap();
            c.settle(id, Resolution::Charged(None)).unwrap();
            crate::fs_private::fail_next_atomic_write_at(stage);
            assert!(save_budget_config(dir.path(), &c).is_err());
            for _ in 0..2 {
                let mut current = read_budget_config_strict(dir.path()).unwrap();
                let (remaining, spent, reserved) = totals(&current, DEC);
                assert_eq!(remaining, Some(0));
                assert_eq!(spent + reserved, 2);
                assert!(current.reserve(P, KEY, 1, None, DEC).is_err());
                current.settle(id, Resolution::Charged(None)).unwrap();
                save_budget_config(dir.path(), &current).unwrap();
            }
            let after = read_budget_config_strict(dir.path()).unwrap();
            assert_eq!(totals(&after, DEC), (Some(0), 2, 0));
        }
    }

    #[tokio::test]
    async fn explicit_correction_needs_an_idle_provider_and_an_exact_hold() {
        let dir = TempStateDir::new();
        let p = dir.path();
        let work = crate::runtime::BackgroundWork::default();
        let admission = super::super::providers::Admission {
            check: &super::super::DispatchCheck::uncacheable(p),
            dir: p,
            policy: None,
            work: &work,
            commits: None,
            dispatched: None,
        };
        let name = P.as_str();
        save_budget_config(p, &allowance(1, AllowancePeriod::Once)).unwrap();
        let active = Active::begin(admission, P, KEY.into(), 1).await.unwrap();
        let id = pending_credits(p, name).unwrap()[0].id;
        assert!(correct_credit(p, name, id, false).is_err());
        assert!(budget::declare_user_budget(p, name, BudgetDeclaration::Clear).is_err());
        active.unsent().await.unwrap();
        assert!(pending_credits(p, name).unwrap().is_empty());
        let uncertain = Active::begin(admission, P, KEY.into(), 1).await.unwrap();
        uncertain.transmitted().store(true, Ordering::Relaxed);
        drop(uncertain);
        assert!(correct_credit(p, name, id, false).is_err());
        let id = pending_credits(p, name).unwrap()[0].id;
        assert!(correct_credit(p, "brave", id, false).is_err());
        correct_credit(p, name, id, true).unwrap();
        assert!(correct_credit(p, name, id, true).is_err());
        assert_eq!(
            totals(&read_budget_config_strict(p).unwrap(), JAN),
            (Some(0), 1, 0)
        );
    }

    #[test]
    fn pre_upgrade_reports_are_ceilings_until_replaced_with_complete_observations() {
        use super::super::migrate_session;
        let state = TempStateDir::new();
        let dir = state.path();
        let old = serde_json::json!({"tavily": {"key_fingerprint":KEY, "budget":{
            "remaining":10,"limit":10,"source":"usage_endpoint","observed_at_epoch_secs":DEC
        }}});
        state.write_private_file("search-state.json", old.to_string());
        for activate in [false, true, true] {
            assert_eq!(
                migrate_session(dir, activate).unwrap().limits_only,
                ["tavily"]
            );
        }
        budget::declare_user_budget(dir, "tavily", BudgetDeclaration::Paid(false)).unwrap();
        let mut config = read_budget_config_strict(dir).unwrap();
        let policy = Some(BudgetPolicy::FreeOnly);
        let view = config.view(P, Some(KEY), 1, DEC).1.unwrap();
        assert!(view.free && !view.balance_known);
        assert!(config.reserve(P, KEY, 1, policy, DEC).is_err());
        let active = config.reserve(P, KEY, 2, None, DEC).unwrap();
        config.settle(active, Resolution::Charged(None)).unwrap();
        save_budget_config(dir, &config).unwrap();
        let refresh = |report| {
            let _lock = acquire_private_lock(&dir.join(LOCK_FILE_NAME)).unwrap();
            let fence = read_budget_config_strict(dir).unwrap().fence(P, KEY);
            record_report_locked(dir, P, KEY, fence, report).unwrap();
            read_budget_config_strict(dir).unwrap()
        };
        for (amount, available) in [(15, 8), (3, 3), (10, 3)] {
            let mut partial = reported(amount);
            partial.source = BudgetSource::Ceiling;
            let mut config = refresh(partial);
            assert_eq!(totals(&config, DEC), (Some(available), 2, 0));
            assert!(config.reserve(P, KEY, 1, policy, DEC).is_err());
        }
        // A separately confirmed declaration authorizes only the intersection.
        budget::declare_user_budgets(
            dir,
            "tavily",
            &[
                BudgetDeclaration::Allowance {
                    credits: 12,
                    period: AllowancePeriod::Once,
                },
                BudgetDeclaration::Paid(false),
            ],
        )
        .unwrap();
        let mut config = read_budget_config_strict(dir).unwrap();
        assert_eq!(totals(&config, DEC), (Some(3), 0, 0));
        let id = config.reserve(P, KEY, 2, policy, DEC).unwrap();
        assert!(config.reserve(P, KEY, 2, policy, DEC).is_err());
        config.settle(id, Resolution::Uncharged).unwrap();
        let mut partial = reported(0);
        partial.source = BudgetSource::Ceiling;
        let mut config = refresh(partial);
        assert!(config.reserve(P, KEY, 1, None, DEC).is_err());
        let mut config = refresh(reported(4));
        assert_eq!(totals(&config, DEC), (Some(4), 0, 0));
        assert!(config.reserve(P, KEY, 2, policy, DEC).is_ok());
        assert!(migrate_session(dir, false).unwrap().limits_only.is_empty());
    }

    #[test]
    fn a_ledger_report_must_match_the_providers_actual_contract() {
        let mut r = reported(2);
        assert!(r.valid_for(P));
        r.cycle_end_epoch_secs = Some(JAN);
        assert!(!r.valid_for(P));
        assert!(!r.valid_for(ConcreteProvider::Firecrawl));
        r.cycle_start_epoch_secs = Some(DEC);
        assert!(r.valid_for(ConcreteProvider::Firecrawl));
        r.source = BudgetSource::Header;
        assert!(!r.valid_for(ConcreteProvider::Brave));
        r.cycle_start_epoch_secs = None;
        assert!(r.valid_for(ConcreteProvider::Brave));
        r.limit = None;
        assert!(!r.valid_for(ConcreteProvider::Brave));
        r.cycle_end_epoch_secs = None;
        r.source = BudgetSource::UsageEndpoint;
        assert!(!r.valid_for(P));
        assert!(!r.valid_for(ConcreteProvider::Exa));
    }

    #[test]
    fn free_requires_two_independent_facts_and_multi_credit_requests_are_indivisible() {
        let mut c = BudgetConfig {
            policy: Some(BudgetPolicy::FreeOnly),
            ..Default::default()
        };
        assert!(c.reserve(P, KEY, 1, None, DEC).is_err());
        c.book.account_mut(P.as_str(), KEY).unwrap().report = Some(reported(1));
        assert!(c.reserve(P, KEY, 1, None, DEC).is_err());
        c.providers.insert(
            P.as_str().into(),
            UserBudget {
                free: true,
                ..Default::default()
            },
        );
        assert!(c.reserve(P, KEY, 2, None, DEC).is_err());
        assert!(c.reserve(P, KEY, 1, None, DEC).is_ok());
        assert!(c.reserve(P, KEY, 1, None, DEC).is_err());
        let exa = ConcreteProvider::Exa;
        let mut estimate = budget::default_budget(exa).unwrap();
        estimate.free = true;
        c.providers.insert("exa".into(), estimate);
        assert!(c.reserve(exa, KEY, 1, None, DEC).is_err());
    }

    #[test]
    fn parallel_intermediate_credit_reservations_validate_and_reject_out_of_range_costs() {
        let p = ConcreteProvider::Parallel;
        let mut c = BudgetConfig {
            policy: Some(BudgetPolicy::FreeOnly),
            ..Default::default()
        };
        c.providers.insert(
            p.as_str().into(),
            UserBudget {
                allowance: Some(20_000),
                period: Some(AllowancePeriod::Once),
                free: true,
                declared_at_epoch_secs: DEC,
                origin: GrantOrigin::Declared,
                ..UserBudget::default()
            },
        );
        for cost in [1u64, 6, 11, 15] {
            let id = c.reserve(p, KEY, cost, None, DEC).unwrap();
            c.validate().unwrap();
            c.settle(id, Resolution::Charged(None)).unwrap();
            c.validate().unwrap();
        }
        assert_eq!(c.providers["parallel"].spent, 33);

        // Out-of-range pending costs fail ledger validation.
        let bad_id = c.reserve(p, KEY, 1, None, DEC).unwrap();
        c.book.pending.get_mut(&bad_id).unwrap().cost = 16;
        assert!(c.validate().is_err());
        c.book.pending.get_mut(&bad_id).unwrap().cost = 0;
        assert!(c.validate().is_err());
    }
}
