//! Deterministic 4-step compaction for [`PrState`] within GitHub Actions'
//! `48 KB` single-variable limit.
//!
//! See `docs/design/03-state-concurrency-and-security.md` §4.
//!
//! **Invariants:**
//! - Compaction **never** deletes any entry in `pending_dispatches`, nor any
//!   `attempt_ledger` entry referenced by an active `pending_dispatches` entry.
//! - Compaction is **strongly exception-safe**: if step 4 returns
//!   [`StateError::BudgetExceeded`], the caller's [`PrState`] is left untouched.
//! - All tie-breakers are deterministic (no hash-map iteration order).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};

use crate::error::StateError;
use crate::pr::state::{AttemptLedgerEntry, PrState, ledger_key};
use crate::quota::{
    ONE_HOUR, QuotaLimits, SEVEN_DAYS, is_in_rolling_window, prune_rolling_timestamps,
    sync_monthly_window, truncate_seconds,
};
use crate::types::{CommitSha, PrNumber, ProviderName};

/// Default soft state budget (`44_000` bytes), safely below GitHub's `48 KB` limit.
pub const DEFAULT_MAX_BYTES: usize = 44_000;

/// Minimum allowed `state.max_bytes` configuration value (`8_192` bytes).
pub const MIN_MAX_BYTES: usize = 8_192;

/// Maximum allowed `state.max_bytes` configuration value (`48_000` bytes).
pub const MAX_MAX_BYTES: usize = 48_000;

/// Default headroom reserved when persisting a new `Submitting` receipt so
/// subsequent settlement writes cannot overflow `max_bytes`.
pub const DEFAULT_RESERVE_HEADROOM_BYTES: usize = 2_048;

/// Default retention horizon for unreferenced `attempt_ledger` entries.
pub const DEFAULT_LEDGER_TTL_DAYS: u32 = 30;

/// Default upper bound on `attempt_ledger` entries.
pub const DEFAULT_MAX_LEDGER_ENTRIES: usize = 200;

/// Retention window for non-zero `monthly_count` on orphan providers absent
/// from configuration.
const ORPHAN_MONTHLY_RETENTION_DAYS: i64 = 31;

/// Configuration governing [`compact_pr_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionConfig {
    pub max_bytes: usize,
    pub reserve_headroom_bytes: usize,
    pub ledger_ttl_days: u32,
    pub max_ledger_entries: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            reserve_headroom_bytes: DEFAULT_RESERVE_HEADROOM_BYTES,
            ledger_ttl_days: DEFAULT_LEDGER_TTL_DAYS,
            max_ledger_entries: DEFAULT_MAX_LEDGER_ENTRIES,
        }
    }
}

impl CompactionConfig {
    /// Returns the effective byte limit for `mode`.
    #[must_use]
    pub const fn effective_limit(&self, mode: CompactionMode) -> usize {
        match mode {
            CompactionMode::Standard => self.max_bytes,
            CompactionMode::ReserveSubmitting => {
                self.max_bytes.saturating_sub(self.reserve_headroom_bytes)
            }
        }
    }
}

/// Budget selection mode for [`compact_pr_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionMode {
    /// Normal save (`Pending`, settlement, adoption, eviction, reset): `limit = max_bytes`.
    Standard,
    /// Saving a new `Submitting` receipt: `limit = max_bytes - reserve_headroom_bytes`.
    ReserveSubmitting,
}

/// Counts of entries pruned or trimmed by [`compact_pr_state`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CompactionReport {
    pub pruned_timestamps_7d: usize,
    pub cleared_cooldowns: usize,
    pub cleared_exhausted: usize,
    pub cleared_author_cooldowns: usize,
    pub pruned_cleared_watermarks: usize,
    pub rolled_monthly_windows: usize,
    pub dropped_orphan_providers: usize,
    pub trimmed_timestamps_over_1h: usize,
    pub dropped_ledger_ttl: usize,
    pub dropped_ledger_cap: usize,
    pub dropped_ledger_budget: usize,
    pub serialized_bytes: usize,
}

/// Runs the deterministic 4-step compaction ladder on `state` at `now`.
///
/// 1. **Routine prune (always):** removes `dispatch_timestamps <= now - 7d`,
///    clears expired `cooldown_until` / `exhausted_until` / `author_cooldowns`,
///    prunes `cleared_before_attempt` entries absent from `attempt_ledger`,
///    advances elapsed `monthly_window_start` for configured providers with
///    `monthly_cap.is_some()`, and drops idle orphan providers.
/// 2. **Trim `> 1h` timestamps (only if `compact_len > limit`):** trims oldest
///    `> 1h` timestamps first from providers with `rolling_7d_cap == None`,
///    then trims only redundant `> 1h` timestamps from capped providers while
///    preserving at least the `rolling_7d_cap` newest within 7 days plus all
///    timestamps inside the rolling 1-hour window.
/// 3. **Ledger TTL & size cap:** drops unreferenced `attempt_ledger` entries
///    older than `now - ledger_ttl_days`, then drops oldest unreferenced
///    entries while `attempt_ledger.len() > max_ledger_entries` or
///    `compact_len > limit`, dropping older SHAs for a PR before its newest
///    completed entry to preserve derived stickiness. Also removes any newly
///    stale `cleared_before_attempt` watermarks for dropped ledger entries.
/// 4. **Hard fail:** returns [`StateError::BudgetExceeded`] (with `max_bytes`
///    equal to the effective `limit`) without mutating `state` if still over
///    budget.
pub fn compact_pr_state(
    state: &mut PrState,
    configured_providers: &BTreeMap<ProviderName, QuotaLimits>,
    config: &CompactionConfig,
    mode: CompactionMode,
    now: DateTime<Utc>,
) -> Result<CompactionReport, StateError> {
    compact_pr_state_preserving(
        state,
        configured_providers,
        config,
        mode,
        now,
        &BTreeSet::new(),
    )
}

/// Variant of [`compact_pr_state`] that additionally protects `protected_keys`
/// (for example, `attempt_ledger` entries whose `cleared_before_attempt`
/// watermarks were just established by `reset --clear-pending`) from TTL,
/// `max_ledger_entries`, and byte-budget eviction.
///
/// If preserving those entries pushes compact JSON above `limit`, returns
/// [`StateError::BudgetExceeded`] without mutating `state`.
pub(crate) fn compact_pr_state_preserving(
    state: &mut PrState,
    configured_providers: &BTreeMap<ProviderName, QuotaLimits>,
    config: &CompactionConfig,
    mode: CompactionMode,
    now: DateTime<Utc>,
    protected_keys: &BTreeSet<(PrNumber, CommitSha)>,
) -> Result<CompactionReport, StateError> {
    let now_sec = truncate_seconds(now);
    let limit = config.effective_limit(mode);
    let mut candidate = state.clone();
    let mut report = CompactionReport::default();

    // Step 1: Routine prune (always).
    step1_routine_prune(&mut candidate, configured_providers, now_sec, &mut report);

    // Step 2: Trim unenforced > 1h timestamps first (only if compact_len > limit).
    let initial_bytes = encoded_len(&candidate)?;
    if initial_bytes > limit {
        step2_trim_timestamps_over_1h(
            &mut candidate,
            configured_providers,
            now_sec,
            limit,
            initial_bytes,
            &mut report,
        );
        // Re-check orphan providers in case trimming removed their last timestamp,
        // keeping compaction strictly idempotent and reclaiming space before step 3.
        if report.trimmed_timestamps_over_1h > 0 {
            drop_idle_orphan_providers(&mut candidate, configured_providers, now_sec, &mut report);
        }
    }

    // Step 3: Ledger TTL & size cap (and byte budget if still > limit).
    step3_prune_ledger(
        &mut candidate,
        configured_providers,
        config,
        now_sec,
        limit,
        protected_keys,
        &mut report,
    )?;

    // Step 4: Hard fail if still > limit.
    let current_bytes = encoded_len(&candidate)?;
    if current_bytes > limit {
        return Err(StateError::BudgetExceeded {
            bytes: current_bytes,
            max_bytes: limit,
        });
    }

    report.serialized_bytes = current_bytes;
    *state = candidate;
    Ok(report)
}

fn step1_routine_prune(
    state: &mut PrState,
    configured_providers: &BTreeMap<ProviderName, QuotaLimits>,
    now_sec: DateTime<Utc>,
    report: &mut CompactionReport,
) {
    let ledger_keys: BTreeSet<String> = state
        .attempt_ledger
        .iter()
        .map(|entry| ledger_key(entry.pr_number, &entry.sha))
        .collect();

    for (name, provider) in &mut state.providers {
        report.pruned_timestamps_7d +=
            prune_rolling_timestamps(&mut provider.dispatch_timestamps, now_sec, SEVEN_DAYS);

        if provider
            .cooldown_until
            .is_some_and(|until| truncate_seconds(until) <= now_sec)
        {
            provider.cooldown_until = None;
            provider.cooldown_kind = None;
            provider.cooldown_reason = None;
            report.cleared_cooldowns += 1;
        }

        if provider
            .exhausted_until
            .is_some_and(|until| truncate_seconds(until) <= now_sec)
        {
            provider.exhausted_until = None;
            provider.exhausted_reason = None;
            report.cleared_exhausted += 1;
        }

        let authors_before = provider.author_cooldowns.len();
        provider
            .author_cooldowns
            .retain(|_, ac| truncate_seconds(ac.cooldown_until) > now_sec);
        report.cleared_author_cooldowns += authors_before - provider.author_cooldowns.len();

        let watermarks_before = provider.cleared_before_attempt.len();
        provider
            .cleared_before_attempt
            .retain(|key, _| ledger_keys.contains(key));
        report.pruned_cleared_watermarks +=
            watermarks_before - provider.cleared_before_attempt.len();

        if let Some(limits) = configured_providers.get(name) {
            if limits.monthly_cap.is_some() {
                if provider.monthly_window_start.is_some() {
                    let prev_start = provider.monthly_window_start;
                    sync_monthly_window(
                        &mut provider.monthly_window_start,
                        &mut provider.monthly_count,
                        now_sec,
                        limits.monthly_cap,
                        limits.reset_day,
                    );
                    if provider.monthly_window_start != prev_start {
                        report.rolled_monthly_windows += 1;
                    }
                }
            } else if provider.monthly_window_start.is_some() || provider.monthly_count > 0 {
                // PR provider state is keyed 1-to-1 by ProviderName (never shared);
                // clear stale monthly accounting when monthly_cap is removed (03 §4).
                provider.monthly_window_start = None;
                provider.monthly_count = 0;
                report.rolled_monthly_windows += 1;
            }
        }
    }

    drop_idle_orphan_providers(state, configured_providers, now_sec, report);
}

fn drop_idle_orphan_providers(
    state: &mut PrState,
    configured_providers: &BTreeMap<ProviderName, QuotaLimits>,
    now_sec: DateTime<Utc>,
    report: &mut CompactionReport,
) {
    let pending_providers: BTreeSet<ProviderName> = state
        .pending_dispatches
        .values()
        .map(|receipt| receipt.provider.clone())
        .collect();
    let monthly_cutoff = now_sec.checked_sub_signed(TimeDelta::days(ORPHAN_MONTHLY_RETENTION_DAYS));

    let providers_before = state.providers.len();
    state.providers.retain(|name, provider| {
        if configured_providers.contains_key(name) {
            return true;
        }
        let has_active_breaker = provider.cooldown_until.is_some()
            || provider.exhausted_until.is_some()
            || !provider.author_cooldowns.is_empty();
        let has_pending = pending_providers.contains(name);
        let has_timestamps = !provider.dispatch_timestamps.is_empty();
        let has_watermarks = !provider.cleared_before_attempt.is_empty();
        let has_unexpired_monthly = provider.monthly_count > 0
            && match (provider.monthly_window_start, monthly_cutoff) {
                (Some(ws), Some(cutoff)) => truncate_seconds(ws) > cutoff,
                (Some(_), None) => true,
                (None, _) => false,
            };
        has_active_breaker
            || has_pending
            || has_timestamps
            || has_watermarks
            || has_unexpired_monthly
    });
    report.dropped_orphan_providers += providers_before - state.providers.len();
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct TrimmableTimestamp {
    ts: DateTime<Utc>,
    provider: ProviderName,
    index: usize,
    json_len: usize,
}

fn step2_trim_timestamps_over_1h(
    state: &mut PrState,
    configured_providers: &BTreeMap<ProviderName, QuotaLimits>,
    now_sec: DateTime<Utc>,
    limit: usize,
    mut current_bytes: usize,
    report: &mut CompactionReport,
) {
    let mut uncapped: Vec<TrimmableTimestamp> = Vec::new();
    let mut capped_excess: Vec<TrimmableTimestamp> = Vec::new();
    let mut remaining_counts: BTreeMap<ProviderName, usize> = BTreeMap::new();

    for (name, provider) in &state.providers {
        remaining_counts.insert(name.clone(), provider.dispatch_timestamps.len());
        let rolling_7d_cap = configured_providers
            .get(name)
            .and_then(|limits| limits.rolling_7d_cap);

        let mut protected: BTreeSet<usize> = BTreeSet::new();
        for (idx, &ts) in provider.dispatch_timestamps.iter().enumerate() {
            if is_in_rolling_window(ts, now_sec, ONE_HOUR) {
                protected.insert(idx);
            }
        }
        if let Some(cap) = rolling_7d_cap {
            // Protect one matching timestamp for each active unsettled (refundable)
            // pending receipt so a later refund cannot undercount consumed quota,
            // then preserve the `cap` newest *non-pending* (irrevocably consumed)
            // timestamps within 7 days.
            let mut pending_indices: BTreeSet<usize> = BTreeSet::new();
            for receipt in state.pending_dispatches.values() {
                if &receipt.provider == name && !receipt.reservation_settled {
                    let target = truncate_seconds(receipt.dispatched_at);
                    if let Some(idx) = provider
                        .dispatch_timestamps
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(idx, &ts)| {
                            (!pending_indices.contains(&idx) && truncate_seconds(ts) == target)
                                .then_some(idx)
                        })
                    {
                        pending_indices.insert(idx);
                        protected.insert(idx);
                    }
                }
            }
            let keep = usize::try_from(cap.get()).unwrap_or(usize::MAX);
            let mut consumed_by_newest: Vec<(DateTime<Utc>, usize)> = provider
                .dispatch_timestamps
                .iter()
                .enumerate()
                .filter(|(idx, _)| !pending_indices.contains(idx))
                .map(|(idx, &ts)| (truncate_seconds(ts), idx))
                .collect();
            consumed_by_newest.sort_by(|a, b| b.cmp(a));
            for (_, idx) in consumed_by_newest.into_iter().take(keep) {
                protected.insert(idx);
            }
        }

        let target = if rolling_7d_cap.is_none() {
            &mut uncapped
        } else {
            &mut capped_excess
        };

        for (idx, &ts) in provider.dispatch_timestamps.iter().enumerate() {
            if !protected.contains(&idx) {
                target.push(TrimmableTimestamp {
                    ts: truncate_seconds(ts),
                    provider: name.clone(),
                    index: idx,
                    json_len: json_encoded_len(&ts),
                });
            }
        }
    }

    uncapped.sort();
    capped_excess.sort();

    let mut to_remove: BTreeMap<ProviderName, BTreeSet<usize>> = BTreeMap::new();
    for item in uncapped.into_iter().chain(capped_excess) {
        if current_bytes <= limit {
            break;
        }
        if let Some(rem) = remaining_counts.get_mut(&item.provider) {
            let delta = item.json_len + usize::from(*rem > 1);
            *rem -= 1;
            current_bytes = current_bytes.saturating_sub(delta);
            to_remove
                .entry(item.provider)
                .or_default()
                .insert(item.index);
            report.trimmed_timestamps_over_1h += 1;
        }
    }

    for (name, indices) in to_remove {
        if let Some(provider) = state.providers.get_mut(&name) {
            let mut idx = 0usize;
            provider.dispatch_timestamps.retain(|_| {
                let keep = !indices.contains(&idx);
                idx += 1;
                keep
            });
        }
    }
}

fn step3_prune_ledger(
    state: &mut PrState,
    configured_providers: &BTreeMap<ProviderName, QuotaLimits>,
    config: &CompactionConfig,
    now_sec: DateTime<Utc>,
    limit: usize,
    protected_keys: &BTreeSet<(PrNumber, CommitSha)>,
    report: &mut CompactionReport,
) -> Result<(), StateError> {
    let mut referenced_for_ttl: BTreeSet<(PrNumber, CommitSha)> = state
        .pending_dispatches
        .values()
        .map(|receipt| (receipt.pr_number, receipt.sha.clone()))
        .collect();
    referenced_for_ttl.extend(protected_keys.iter().cloned());

    // 3a: TTL expiry (never dropping entries referenced by active pending_dispatches
    // or explicitly protected reset keys).
    let ttl_days = i64::from(config.ledger_ttl_days);
    if let Some(cutoff) = now_sec.checked_sub_signed(TimeDelta::days(ttl_days)) {
        let mut dropped_keys: Vec<String> = Vec::new();
        state.attempt_ledger.retain(|entry| {
            let is_ref = referenced_for_ttl.contains(&(entry.pr_number, entry.sha.clone()));
            let keep = is_ref || truncate_seconds(entry.updated_at) >= cutoff;
            if !keep {
                dropped_keys.push(ledger_key(entry.pr_number, &entry.sha));
            }
            keep
        });
        report.dropped_ledger_ttl += dropped_keys.len();
        let watermarks_before = report.pruned_cleared_watermarks;
        prune_watermarks_for_keys(state, &dropped_keys, report);
        // Re-check orphan providers immediately if TTL dropped a provider's final
        // watermark, preserving single-pass idempotence and freeing its bytes before 3b/4.
        if report.pruned_cleared_watermarks > watermarks_before {
            drop_idle_orphan_providers(state, configured_providers, now_sec, report);
        }
    }

    // 3b: Size cap & byte budget. Keep non-expired entries that back any provider's
    // `cleared_before_attempt` watermark protected across subsequent saves as well,
    // so tight `max_ledger_entries` or budget pressure cannot silently drop an active
    // recovery watermark (expiring cleanly only once TTL elapses in 3a).
    let watermark_keys: BTreeSet<String> = state
        .providers
        .values()
        .flat_map(|provider| provider.cleared_before_attempt.keys().cloned())
        .collect();
    let mut referenced = referenced_for_ttl;
    for entry in &state.attempt_ledger {
        if watermark_keys.contains(&ledger_key(entry.pr_number, &entry.sha)) {
            referenced.insert((entry.pr_number, entry.sha.clone()));
        }
    }

    // Evict oldest unreferenced entries globally
    // (`updated_at` ascending), breaking same-timestamp ties by dropping
    // non-newest-completed entries before a PR's newest completed entry so
    // older SHAs for a PR are dropped before its sticky completed entry (03 §4).
    let newest_completed = newest_completed_per_pr(&state.attempt_ledger);
    let candidates =
        sorted_ledger_eviction_candidates(&state.attempt_ledger, &referenced, &newest_completed);

    let mut drop_indices: BTreeSet<usize> = BTreeSet::new();
    let mut dropped_keys: Vec<String> = Vec::new();
    let mut remaining_ledger = state.attempt_ledger.len();

    let mut cursor = 0usize;
    while remaining_ledger > config.max_ledger_entries && cursor < candidates.len() {
        let (_, _, pr, ref sha, idx) = candidates[cursor];
        drop_indices.insert(idx);
        dropped_keys.push(ledger_key(pr, sha));
        remaining_ledger -= 1;
        report.dropped_ledger_cap += 1;
        cursor += 1;
    }

    if !drop_indices.is_empty() {
        remove_ledger_indices(state, &drop_indices);
        prune_watermarks_for_keys(state, &dropped_keys, report);
        drop_indices.clear();
        dropped_keys.clear();
    }

    let mut current_bytes = encoded_len(state)?;
    if current_bytes > limit && cursor < candidates.len() {
        // Re-index remaining candidates so indices stay exact after cap removal.
        let remaining_candidates = sorted_ledger_eviction_candidates(
            &state.attempt_ledger,
            &referenced,
            &newest_completed,
        );

        let mut remaining_watermarks: BTreeMap<ProviderName, usize> = state
            .providers
            .iter()
            .map(|(name, p)| (name.clone(), p.cleared_before_attempt.len()))
            .collect();
        let mut remaining_entries = state.attempt_ledger.len();

        for (_, _, pr, sha, idx) in remaining_candidates {
            if current_bytes <= limit {
                break;
            }
            let entry_len = json_encoded_len(&state.attempt_ledger[idx]);
            let mut delta = entry_len + usize::from(remaining_entries > 1);
            let key = ledger_key(pr, &sha);
            for (name, provider) in &state.providers {
                if let Some(&watermark) = provider.cleared_before_attempt.get(&key)
                    && let Some(wm_rem) = remaining_watermarks.get_mut(name)
                {
                    delta += json_encoded_len(&key)
                        + 1
                        + json_encoded_len(&watermark)
                        + usize::from(*wm_rem > 1);
                    *wm_rem -= 1;
                }
            }
            remaining_entries -= 1;
            current_bytes = current_bytes.saturating_sub(delta);
            drop_indices.insert(idx);
            dropped_keys.push(key);
            report.dropped_ledger_budget += 1;
        }

        if !drop_indices.is_empty() {
            remove_ledger_indices(state, &drop_indices);
            prune_watermarks_for_keys(state, &dropped_keys, report);
        }
    }

    Ok(())
}

fn sorted_ledger_eviction_candidates(
    ledger: &[AttemptLedgerEntry],
    referenced: &BTreeSet<(PrNumber, CommitSha)>,
    newest_completed: &BTreeMap<PrNumber, CommitSha>,
) -> Vec<(DateTime<Utc>, bool, PrNumber, CommitSha, usize)> {
    let mut candidates: Vec<(DateTime<Utc>, bool, PrNumber, CommitSha, usize)> = ledger
        .iter()
        .enumerate()
        .filter(|(_, entry)| !referenced.contains(&(entry.pr_number, entry.sha.clone())))
        .map(|(idx, entry)| {
            let is_newest = newest_completed
                .get(&entry.pr_number)
                .is_some_and(|sha| sha == &entry.sha);
            (
                truncate_seconds(entry.updated_at),
                is_newest,
                entry.pr_number,
                entry.sha.clone(),
                idx,
            )
        })
        .collect();
    candidates.sort();
    candidates
}

fn newest_completed_per_pr(ledger: &[AttemptLedgerEntry]) -> BTreeMap<PrNumber, CommitSha> {
    let mut best: BTreeMap<PrNumber, (DateTime<Utc>, CommitSha)> = BTreeMap::new();
    for entry in ledger {
        if entry.completed_provider.is_none() {
            continue;
        }
        let candidate = (truncate_seconds(entry.updated_at), entry.sha.clone());
        match best.get(&entry.pr_number) {
            Some(existing) if *existing >= candidate => {}
            _ => {
                best.insert(entry.pr_number, candidate);
            }
        }
    }
    best.into_iter().map(|(pr, (_, sha))| (pr, sha)).collect()
}

fn remove_ledger_indices(state: &mut PrState, indices: &BTreeSet<usize>) {
    let mut idx = 0usize;
    state.attempt_ledger.retain(|_| {
        let keep = !indices.contains(&idx);
        idx += 1;
        keep
    });
}

fn prune_watermarks_for_keys(state: &mut PrState, keys: &[String], report: &mut CompactionReport) {
    if keys.is_empty() {
        return;
    }
    for provider in state.providers.values_mut() {
        for key in keys {
            if provider.cleared_before_attempt.remove(key).is_some() {
                report.pruned_cleared_watermarks += 1;
            }
        }
    }
}

fn encoded_len(state: &PrState) -> Result<usize, StateError> {
    state.to_json_bytes().map(|bytes| bytes.len())
}

fn json_encoded_len<T: serde::Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(0, |bytes| bytes.len())
}
