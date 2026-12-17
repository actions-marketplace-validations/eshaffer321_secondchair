//! Local CLI execution interface, adapters, state, and failover cascade.
//!
//! Purely local to M1A: zero `reqwest`, zero GitHub types, and zero PR state.
//! [`run_local`] executes ordered local profiles using the three-step unlocked
//! lifecycle on [`state::FileLocalStore`] (`reserve` → unlocked `adapter.run()`
//! → `settle`), reusing [`state::BucketCandidate::from_profile`] so each
//! profile persists its own `expires_at` deadline.

pub mod coderabbit_cli;
pub mod command;
pub mod state;
pub mod subprocess;

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use tracing::debug;

use crate::config::{DEFAULT_COMMAND_TIMEOUT_SECONDS, LocalProfileConfig};
use crate::env::EnvLookup;
use crate::error::{StateError, exit_code};
use crate::local::coderabbit_cli::{CodeRabbitCliAdapter, PAID_CREDITS_CONFIRMATION_REASON};
use crate::local::command::CommandAdapter;
use crate::local::state::{
    BucketCandidate, CooldownReason, CooldownSpec, FileLocalStore, ReservationSettlement,
    SkipReason,
};
use crate::quota::{monthly_window_bounds, truncate_seconds};
use crate::types::{
    BucketId, CommitSha, CooldownKind, LimitScope, MAX_COOLDOWN_MINUTES, ProviderName, RepoSlug,
};

/// Runtime context supplied to [`LocalAdapter::run`].
///
/// [`fmt::Debug`] redacts `env` so environment variable values are never
/// formatted.
pub struct LocalRuntime {
    pub worktree_root: PathBuf,
    pub base_ref: String,
    pub head_sha: Option<CommitSha>,
    pub repo: Option<RepoSlug>,
    pub env: Arc<dyn EnvLookup>,
}

impl fmt::Debug for LocalRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalRuntime")
            .field("worktree_root", &self.worktree_root)
            .field("base_ref", &self.base_ref)
            .field("head_sha", &self.head_sha)
            .field("repo", &self.repo)
            .field("env", &"[REDACTED]")
            .finish()
    }
}

/// Terminal outcome returned by a single [`LocalAdapter::run`] invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalOutcome {
    Completed {
        exit_code: i32,
        stdout: String,
        stderr: String,
        duration_ms: u64,
        /// True if the CLI reused a previous checkpoint (do not debit quota).
        reused: bool,
        /// True if no review ran (e.g., no changes; release reservation).
        review_skipped: bool,
    },
    /// Severity gate triggered (e.g., `coderabbit review --agent --gate major`, exit 2).
    /// Counts as a completed review; does NOT cascade to fallback.
    GateFailed {
        exit_code: i32,
        stdout: String,
        stderr: String,
        duration_ms: u64,
    },
    RateLimited {
        retry_after: Option<Duration>,
        scope: LimitScope,
        reason: String,
    },
    FailedTransient {
        reason: String,
        partial_stdout: Option<String>,
    },
    FailedConfig {
        reason: String,
    },
}

/// Internal adapter contract for executing a single local reviewer profile.
#[async_trait]
pub trait LocalAdapter: Send + Sync {
    fn profile_id(&self) -> &ProviderName;
    fn bucket(&self) -> &BucketId;
    async fn run(&self, rt: &LocalRuntime, timeout: Duration) -> LocalOutcome;
}

/// Constructs the concrete [`LocalAdapter`] corresponding to `profile`.
#[must_use]
pub fn adapter_for_profile(
    profile_id: ProviderName,
    profile: &LocalProfileConfig,
) -> Box<dyn LocalAdapter> {
    match profile {
        LocalProfileConfig::CodeRabbitCli(cfg) => {
            Box::new(CodeRabbitCliAdapter::new(profile_id, cfg.clone()))
        }
        LocalProfileConfig::Command(cfg) => Box::new(CommandAdapter::new(profile_id, cfg.clone())),
    }
}

/// Options controlling [`run_local`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LocalRunOptions {
    /// When `true`, evaluate readiness read-only without writing state,
    /// creating lock files/directories, or spawning any subprocesses.
    pub dry_run: bool,
}

/// Record of a profile skipped prior to execution because its bucket was in
/// cooldown or had reached a quota cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalSkippedProfile {
    pub profile: ProviderName,
    pub bucket: BucketId,
    pub reason: SkipReason,
}

/// Sanitized outcome summary recorded for each executed profile in a
/// [`LocalRunReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LocalAttemptOutcome {
    Completed {
        exit_code: i32,
        duration_ms: u64,
        reused: bool,
        review_skipped: bool,
    },
    GateFailed {
        exit_code: i32,
        duration_ms: u64,
    },
    RateLimited {
        scope: LimitScope,
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_after_seconds: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cooldown_until: Option<DateTime<Utc>>,
        reason: String,
    },
    FailedTransient {
        reason: String,
        has_partial_stdout: bool,
    },
    FailedConfig {
        reason: String,
    },
}

/// Audit entry for a single profile reserved and executed during [`run_local`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalAttemptRecord {
    pub profile: ProviderName,
    pub bucket: BucketId,
    pub outcome: LocalAttemptOutcome,
}

/// Structured, exit-code-mappable report returned by [`run_local`].
///
/// For non-dry-run variants, `attempts` records every reserved and executed
/// profile in execution order (including the terminating `Completed` or
/// `GateFailed` attempt, when present).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LocalRunReport {
    Completed {
        profile: ProviderName,
        bucket: BucketId,
        exit_code: i32,
        duration_ms: u64,
        reused: bool,
        review_skipped: bool,
        stdout: String,
        stderr: String,
        skipped: Vec<LocalSkippedProfile>,
        attempts: Vec<LocalAttemptRecord>,
    },
    GateFailed {
        profile: ProviderName,
        bucket: BucketId,
        exit_code: i32,
        duration_ms: u64,
        stdout: String,
        stderr: String,
        skipped: Vec<LocalSkippedProfile>,
        attempts: Vec<LocalAttemptRecord>,
    },
    AllExhausted {
        skipped: Vec<LocalSkippedProfile>,
        attempts: Vec<LocalAttemptRecord>,
    },
    AllFailed {
        skipped: Vec<LocalSkippedProfile>,
        attempts: Vec<LocalAttemptRecord>,
    },
    DryRunSelected {
        profile: ProviderName,
        bucket: BucketId,
        skipped: Vec<LocalSkippedProfile>,
    },
    DryRunAllExhausted {
        skipped: Vec<LocalSkippedProfile>,
    },
}

impl LocalRunReport {
    /// Returns the numeric CLI exit code defined in
    /// `docs/design/04-adapters-cli-and-actions.md`.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Completed { .. } | Self::DryRunSelected { .. } => exit_code::SUCCESS,
            Self::GateFailed { .. } => exit_code::USAGE_OR_VALIDATION,
            Self::AllExhausted { .. } | Self::DryRunAllExhausted { .. } => exit_code::ALL_EXHAUSTED,
            Self::AllFailed { .. } => exit_code::ALL_PROVIDERS_FAILED,
        }
    }

    /// Returns the [`ExitCode`] corresponding to [`Self::exit_code`].
    #[must_use]
    pub fn process_exit_code(&self) -> ExitCode {
        ExitCode::from(self.exit_code())
    }
}

/// Executes the ordered local failover cascade over `profiles`.
///
/// Profiles should be resolved via [`crate::config::resolve_local_profiles`];
/// even if a caller supplies duplicate profile IDs, each profile is evaluated
/// and executed at most once within a single call.
///
/// On Unix, child processes run in their own process group (`process_group(0)`),
/// so terminal `SIGINT`/`SIGTERM` is delivered only to `secondchair`. Slice
/// 1A.4's CLI entrypoint should catch termination signals (via `tokio::signal`)
/// and drop the returned future so the active process group is killed.
pub async fn run_local(
    profiles: &[(&ProviderName, &LocalProfileConfig)],
    store: &FileLocalStore,
    rt: &LocalRuntime,
    options: LocalRunOptions,
) -> Result<LocalRunReport, StateError> {
    let entries: Vec<(&LocalProfileConfig, Box<dyn LocalAdapter>)> = profiles
        .iter()
        .map(|(id, profile)| (*profile, adapter_for_profile((*id).clone(), profile)))
        .collect();
    run_local_with_adapters(&entries, store, rt, options).await
}

pub(crate) async fn run_local_with_adapters(
    entries: &[(&LocalProfileConfig, Box<dyn LocalAdapter>)],
    store: &FileLocalStore,
    rt: &LocalRuntime,
    options: LocalRunOptions,
) -> Result<LocalRunReport, StateError> {
    if entries.is_empty() {
        return Ok(if options.dry_run {
            LocalRunReport::DryRunAllExhausted {
                skipped: Vec::new(),
            }
        } else {
            LocalRunReport::AllExhausted {
                skipped: Vec::new(),
                attempts: Vec::new(),
            }
        });
    }

    if options.dry_run {
        return run_dry(entries, store).await;
    }

    let max_timeout = entries
        .iter()
        .map(|(profile, _)| Duration::from_secs(profile.timeout_seconds()))
        .max()
        .unwrap_or(Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECONDS));

    let mut attempted: BTreeSet<ProviderName> = BTreeSet::new();
    let mut skipped_profiles: BTreeSet<ProviderName> = BTreeSet::new();
    let mut skipped = Vec::new();
    let mut attempts = Vec::new();
    let mut cursor = 0usize;

    while cursor < entries.len() {
        let mut batch_indices = Vec::new();
        let mut candidates = Vec::new();
        let mut seen_in_batch: BTreeSet<&ProviderName> = BTreeSet::new();

        for (idx, (profile, adapter)) in entries.iter().enumerate().skip(cursor) {
            let id = adapter.profile_id();
            if attempted.contains(id) || skipped_profiles.contains(id) || !seen_in_batch.insert(id)
            {
                continue;
            }
            batch_indices.push(idx);
            candidates.push(BucketCandidate::from_profile(profile));
        }

        if candidates.is_empty() {
            break;
        }

        let reserve_outcome = store.reserve(candidates, max_timeout).await?;

        for (local_idx, bucket, reason) in reserve_outcome.skipped {
            let orig_idx = batch_indices[local_idx];
            let profile_id = entries[orig_idx].1.profile_id().clone();
            if skipped_profiles.insert(profile_id.clone()) {
                skipped.push(LocalSkippedProfile {
                    profile: profile_id,
                    bucket,
                    reason,
                });
            }
        }

        let Some((local_idx, reservation)) = reserve_outcome.reserved else {
            break;
        };

        let orig_idx = batch_indices[local_idx];
        cursor = orig_idx + 1;
        let (profile, adapter) = &entries[orig_idx];
        let profile_id = adapter.profile_id().clone();
        let bucket = reservation.bucket.clone();
        attempted.insert(profile_id.clone());

        let timeout = Duration::from_secs(profile.timeout_seconds());
        debug!(
            profile = %profile_id,
            bucket = %bucket,
            reservation_id = %reservation.id,
            timeout_seconds = profile.timeout_seconds(),
            "executing reserved local profile"
        );

        let outcome = adapter.run(rt, timeout).await;

        match outcome {
            LocalOutcome::Completed {
                exit_code: code,
                stdout,
                stderr,
                duration_ms,
                reused,
                review_skipped,
            } => {
                let settlement = if reused || review_skipped {
                    ReservationSettlement::Release { cooldown: None }
                } else {
                    ReservationSettlement::Keep { succeeded: true }
                };
                let applied = store.settle(reservation.id.clone(), settlement).await?;
                debug!(
                    profile = %profile_id,
                    reservation_id = %reservation.id,
                    settled = applied,
                    reused,
                    review_skipped,
                    duration_ms,
                    "local profile completed"
                );
                attempts.push(LocalAttemptRecord {
                    profile: profile_id.clone(),
                    bucket: bucket.clone(),
                    outcome: LocalAttemptOutcome::Completed {
                        exit_code: code,
                        duration_ms,
                        reused,
                        review_skipped,
                    },
                });
                return Ok(LocalRunReport::Completed {
                    profile: profile_id,
                    bucket,
                    exit_code: code,
                    duration_ms,
                    reused,
                    review_skipped,
                    stdout,
                    stderr,
                    skipped,
                    attempts,
                });
            }
            LocalOutcome::GateFailed {
                exit_code: code,
                stdout,
                stderr,
                duration_ms,
            } => {
                let applied = store
                    .settle(
                        reservation.id.clone(),
                        ReservationSettlement::Keep { succeeded: true },
                    )
                    .await?;
                debug!(
                    profile = %profile_id,
                    reservation_id = %reservation.id,
                    settled = applied,
                    exit_code = code,
                    duration_ms,
                    "local profile triggered severity gate"
                );
                attempts.push(LocalAttemptRecord {
                    profile: profile_id.clone(),
                    bucket: bucket.clone(),
                    outcome: LocalAttemptOutcome::GateFailed {
                        exit_code: code,
                        duration_ms,
                    },
                });
                return Ok(LocalRunReport::GateFailed {
                    profile: profile_id,
                    bucket,
                    exit_code: code,
                    duration_ms,
                    stdout,
                    stderr,
                    skipped,
                    attempts,
                });
            }
            LocalOutcome::RateLimited {
                retry_after,
                scope,
                reason,
            } => {
                let now = store.now();
                let cooldown = compute_cooldown_spec(now, profile, scope, retry_after, &reason);
                let cooldown_until = cooldown.map(|spec| spec.until);
                let retry_after_seconds = retry_after
                    .filter(|d| !d.is_zero())
                    .map(|d| clamped_retry_after_seconds(d, scope));
                let applied = store
                    .settle(
                        reservation.id.clone(),
                        ReservationSettlement::Release { cooldown },
                    )
                    .await?;
                debug!(
                    profile = %profile_id,
                    reservation_id = %reservation.id,
                    settled = applied,
                    ?scope,
                    "local profile rate limited; cascading"
                );
                attempts.push(LocalAttemptRecord {
                    profile: profile_id,
                    bucket,
                    outcome: LocalAttemptOutcome::RateLimited {
                        scope,
                        retry_after_seconds,
                        cooldown_until,
                        reason,
                    },
                });
            }
            LocalOutcome::FailedTransient {
                reason,
                partial_stdout,
            } => {
                let applied = store
                    .settle(
                        reservation.id.clone(),
                        ReservationSettlement::Release { cooldown: None },
                    )
                    .await?;
                debug!(
                    profile = %profile_id,
                    reservation_id = %reservation.id,
                    settled = applied,
                    "local profile failed transiently; cascading"
                );
                attempts.push(LocalAttemptRecord {
                    profile: profile_id,
                    bucket,
                    outcome: LocalAttemptOutcome::FailedTransient {
                        reason,
                        has_partial_stdout: partial_stdout.is_some(),
                    },
                });
            }
            LocalOutcome::FailedConfig { reason } => {
                let applied = store
                    .settle(
                        reservation.id.clone(),
                        ReservationSettlement::Release { cooldown: None },
                    )
                    .await?;
                debug!(
                    profile = %profile_id,
                    reservation_id = %reservation.id,
                    settled = applied,
                    reason = %reason,
                    "local profile failed configuration check; cascading"
                );
                attempts.push(LocalAttemptRecord {
                    profile: profile_id,
                    bucket,
                    outcome: LocalAttemptOutcome::FailedConfig { reason },
                });
            }
        }
    }

    let any_non_exhaustion_failure = attempts.iter().any(|attempt| {
        matches!(
            attempt.outcome,
            LocalAttemptOutcome::FailedTransient { .. } | LocalAttemptOutcome::FailedConfig { .. }
        )
    });

    Ok(if any_non_exhaustion_failure {
        LocalRunReport::AllFailed { skipped, attempts }
    } else {
        LocalRunReport::AllExhausted { skipped, attempts }
    })
}

async fn run_dry(
    entries: &[(&LocalProfileConfig, Box<dyn LocalAdapter>)],
    store: &FileLocalStore,
) -> Result<LocalRunReport, StateError> {
    let mut state = store.load().await?;
    let now = truncate_seconds(store.now());
    state.prune_expired(now);

    let mut seen: BTreeSet<&ProviderName> = BTreeSet::new();
    let mut skipped = Vec::new();
    for (profile, adapter) in entries {
        let id = adapter.profile_id();
        if !seen.insert(id) {
            continue;
        }
        let candidate = BucketCandidate::from_profile(profile);
        match state.check_bucket_readiness(&candidate.bucket, &candidate.limits, now) {
            Ok(()) => {
                return Ok(LocalRunReport::DryRunSelected {
                    profile: id.clone(),
                    bucket: candidate.bucket,
                    skipped,
                });
            }
            Err(reason) => {
                skipped.push(LocalSkippedProfile {
                    profile: id.clone(),
                    bucket: candidate.bucket,
                    reason,
                });
            }
        }
    }

    Ok(LocalRunReport::DryRunAllExhausted { skipped })
}

/// Upper bound on `retry_after` for rolling-window and fair-use limits (24 hours).
const MAX_ROLLING_RETRY_AFTER_SECONDS: u64 = MAX_COOLDOWN_MINUTES * 60;

/// Upper bound on `retry_after` for billing-cycle limits (31 days).
const MAX_BILLING_RETRY_AFTER_SECONDS: u64 = 31 * 24 * 60 * 60;

fn ceil_duration_seconds(delay: Duration) -> u64 {
    delay
        .as_secs()
        .saturating_add(u64::from(delay.subsec_nanos() > 0))
}

fn clamped_retry_after_seconds(delay: Duration, scope: LimitScope) -> u64 {
    let max_secs = match scope {
        LimitScope::BillingCycle => MAX_BILLING_RETRY_AFTER_SECONDS,
        LimitScope::RollingWindow | LimitScope::FairUse => MAX_ROLLING_RETRY_AFTER_SECONDS,
    };
    ceil_duration_seconds(delay).min(max_secs)
}

fn compute_cooldown_spec(
    now: DateTime<Utc>,
    profile: &LocalProfileConfig,
    scope: LimitScope,
    retry_after: Option<Duration>,
    reason: &str,
) -> Option<CooldownSpec> {
    let now_sec = truncate_seconds(now);
    let max_minutes = i64::try_from(MAX_COOLDOWN_MINUTES).unwrap_or(1_440);
    let fallback_minutes = i64::try_from(profile.cooldown_minutes_fallback())
        .unwrap_or(max_minutes)
        .clamp(1, max_minutes);
    let fallback_until = now_sec.checked_add_signed(TimeDelta::minutes(fallback_minutes));

    let until = if let Some(delay) = retry_after
        && !delay.is_zero()
    {
        let rounded_secs = clamped_retry_after_seconds(delay, scope);
        i64::try_from(rounded_secs)
            .ok()
            .and_then(TimeDelta::try_seconds)
            .and_then(|delta| now_sec.checked_add_signed(delta))
            .or(fallback_until)
    } else if scope == LimitScope::BillingCycle {
        monthly_window_bounds(now_sec, profile.reset_day())
            .map(|(_, end)| end)
            .or(fallback_until)
    } else {
        fallback_until
    }?;

    // Map exclusively into the closed allowlisted enum so raw stderr/secrets
    // can never be persisted to `local-state.json`.
    let cooldown_reason = if reason == PAID_CREDITS_CONFIRMATION_REASON {
        CooldownReason::PaidCreditsConfirmationRequired
    } else {
        CooldownReason::from(scope)
    };

    Some(CooldownSpec {
        until: truncate_seconds(until),
        kind: CooldownKind::RateLimit,
        reason: Some(cooldown_reason),
    })
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::TimeZone;
    use tempfile::tempdir;

    use super::*;
    use crate::clock::test_support::FixedClock;
    use crate::config::{CommandProfile, DEFAULT_MAX_STDIN_BYTES, StdinMode};
    use crate::env::test_support::MapEnv;
    use crate::types::ResetDay;

    struct StubAdapter {
        id: ProviderName,
        bucket: BucketId,
        outcome: LocalOutcome,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl LocalAdapter for StubAdapter {
        fn profile_id(&self) -> &ProviderName {
            &self.id
        }

        fn bucket(&self) -> &BucketId {
            &self.bucket
        }

        async fn run(&self, _rt: &LocalRuntime, _timeout: Duration) -> LocalOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.outcome.clone()
        }
    }

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    fn cmd_profile(
        bucket: &str,
        hourly_cap: Option<u32>,
        monthly_cap: Option<u32>,
        reset_day: u8,
        cooldown_minutes_fallback: u64,
        timeout_seconds: u64,
    ) -> LocalProfileConfig {
        LocalProfileConfig::Command(CommandProfile {
            bucket: BucketId::try_from(bucket).unwrap(),
            argv: vec!["stub".to_owned()],
            stdin_mode: StdinMode::None,
            max_stdin_bytes: DEFAULT_MAX_STDIN_BYTES,
            hourly_cap: hourly_cap.and_then(NonZeroU32::new),
            rolling_7d_cap: None,
            monthly_cap: monthly_cap.and_then(NonZeroU32::new),
            reset_day: ResetDay::new(reset_day).unwrap(),
            credits_per_dispatch: NonZeroU32::MIN,
            cooldown_minutes_fallback,
            timeout_seconds,
            api_key_env: None,
            env_passthrough: vec![],
            rate_limit_exit_codes: vec![],
            rate_limit_patterns: vec![],
        })
    }

    fn runtime(dir: &std::path::Path) -> LocalRuntime {
        LocalRuntime {
            worktree_root: dir.to_path_buf(),
            base_ref: "main".to_owned(),
            head_sha: None,
            repo: None,
            env: Arc::new(MapEnv::default()),
        }
    }

    #[tokio::test]
    async fn dry_run_writes_no_files_and_invokes_no_adapters() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("secondchair").join("local-state.json");
        let now = utc(2026, 12, 17, 12, 0, 0);
        let store = FileLocalStore::with_clock(&state_path, Arc::new(FixedClock::new(now)));
        let rt = runtime(dir.path());

        let profile = cmd_profile("primary", Some(1), None, 1, 60, 300);
        let calls = Arc::new(AtomicUsize::new(0));
        let entries: Vec<(&LocalProfileConfig, Box<dyn LocalAdapter>)> = vec![(
            &profile,
            Box::new(StubAdapter {
                id: ProviderName::try_from("primary").unwrap(),
                bucket: BucketId::try_from("primary").unwrap(),
                outcome: LocalOutcome::FailedTransient {
                    reason: "must not run".to_owned(),
                    partial_stdout: None,
                },
                calls: Arc::clone(&calls),
            }),
        )];

        let report =
            run_local_with_adapters(&entries, &store, &rt, LocalRunOptions { dry_run: true })
                .await
                .unwrap();
        assert_eq!(report.exit_code(), exit_code::SUCCESS);
        assert!(matches!(
            report,
            LocalRunReport::DryRunSelected { ref profile, .. } if profile.as_str() == "primary"
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!state_path.exists());
        assert!(!store.lock_path().exists());
        assert!(!state_path.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn rate_limited_sets_retry_after_fallback_and_billing_cycle_end_and_never_persists_raw_reason()
     {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("local-state.json");
        let now = utc(2026, 12, 17, 12, 0, 0);
        let store = FileLocalStore::with_clock(&state_path, Arc::new(FixedClock::new(now)));
        let rt = runtime(dir.path());

        let secret = "sk-raw-rate-limit-secret-999";
        let p_retry = cmd_profile("b-retry", Some(5), Some(5), 1, 60, 300);
        let p_fallback = cmd_profile("b-fallback", Some(5), Some(5), 1, 45, 300);
        let p_billing = cmd_profile("b-billing", Some(5), Some(5), 15, 60, 300);
        let p_paid = cmd_profile("b-paid", Some(5), Some(5), 1, 30, 300);

        let entries: Vec<(&LocalProfileConfig, Box<dyn LocalAdapter>)> = vec![
            (
                &p_retry,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("p-retry").unwrap(),
                    bucket: BucketId::try_from("b-retry").unwrap(),
                    outcome: LocalOutcome::RateLimited {
                        retry_after: Some(Duration::from_millis(120_100)),
                        scope: LimitScope::RollingWindow,
                        reason: format!("raw {secret}"),
                    },
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            ),
            (
                &p_fallback,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("p-fallback").unwrap(),
                    bucket: BucketId::try_from("b-fallback").unwrap(),
                    outcome: LocalOutcome::RateLimited {
                        retry_after: Some(Duration::ZERO),
                        scope: LimitScope::FairUse,
                        reason: format!("fair use {secret}"),
                    },
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            ),
            (
                &p_billing,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("p-billing").unwrap(),
                    bucket: BucketId::try_from("b-billing").unwrap(),
                    outcome: LocalOutcome::RateLimited {
                        retry_after: None,
                        scope: LimitScope::BillingCycle,
                        reason: format!("billing {secret}"),
                    },
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            ),
            (
                &p_paid,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("p-paid").unwrap(),
                    bucket: BucketId::try_from("b-paid").unwrap(),
                    outcome: LocalOutcome::RateLimited {
                        retry_after: None,
                        scope: LimitScope::RollingWindow,
                        reason: PAID_CREDITS_CONFIRMATION_REASON.to_owned(),
                    },
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            ),
        ];

        let report = run_local_with_adapters(&entries, &store, &rt, LocalRunOptions::default())
            .await
            .unwrap();
        assert_eq!(report.exit_code(), exit_code::ALL_EXHAUSTED);
        assert!(
            matches!(report, LocalRunReport::AllExhausted { ref attempts, .. } if attempts.len() == 4)
        );

        let raw_json = std::fs::read_to_string(&state_path).unwrap();
        assert!(!raw_json.contains(secret), "leaked secret into state file");

        let state = store.load().await.unwrap();
        assert!(state.active_reservations.is_empty());
        for b in ["b-retry", "b-fallback", "b-billing", "b-paid"] {
            assert!(state.buckets[b].dispatch_timestamps.is_empty());
            assert_eq!(state.buckets[b].monthly_count, 0);
        }
        assert_eq!(
            state.buckets["b-retry"].cooldown_until,
            Some(utc(2026, 12, 17, 12, 2, 1))
        );
        assert_eq!(
            state.buckets["b-retry"].cooldown_reason,
            Some(CooldownReason::RateLimited)
        );
        assert_eq!(
            state.buckets["b-fallback"].cooldown_until,
            Some(utc(2026, 12, 17, 12, 45, 0))
        );
        assert_eq!(
            state.buckets["b-fallback"].cooldown_reason,
            Some(CooldownReason::FairUseLimited)
        );
        // Dec 17 with reset_day 15 -> current cycle [Dec 15, Jan 15).
        assert_eq!(
            state.buckets["b-billing"].cooldown_until,
            Some(utc(2027, 1, 15, 0, 0, 0))
        );
        assert_eq!(
            state.buckets["b-billing"].cooldown_reason,
            Some(CooldownReason::BillingCycleExhausted)
        );
        assert_eq!(
            state.buckets["b-paid"].cooldown_until,
            Some(utc(2026, 12, 17, 12, 30, 0))
        );
        assert_eq!(
            state.buckets["b-paid"].cooldown_reason,
            Some(CooldownReason::PaidCreditsConfirmationRequired)
        );
    }

    #[tokio::test]
    async fn duplicate_profiles_are_never_executed_twice_and_gate_failed_stops_cascade() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("local-state.json");
        let now = utc(2026, 12, 17, 12, 0, 0);
        let store = FileLocalStore::with_clock(&state_path, Arc::new(FixedClock::new(now)));
        let rt = runtime(dir.path());

        let p_a = cmd_profile("b-a", Some(10), None, 1, 60, 300);
        let p_b = cmd_profile("b-b", Some(10), None, 1, 60, 300);
        let calls_a = Arc::new(AtomicUsize::new(0));
        let calls_b = Arc::new(AtomicUsize::new(0));

        let entries: Vec<(&LocalProfileConfig, Box<dyn LocalAdapter>)> = vec![
            (
                &p_a,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("alpha").unwrap(),
                    bucket: BucketId::try_from("b-a").unwrap(),
                    outcome: LocalOutcome::FailedTransient {
                        reason: "boom".to_owned(),
                        partial_stdout: None,
                    },
                    calls: Arc::clone(&calls_a),
                }),
            ),
            (
                &p_a,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("alpha").unwrap(),
                    bucket: BucketId::try_from("b-a").unwrap(),
                    outcome: LocalOutcome::FailedTransient {
                        reason: "boom".to_owned(),
                        partial_stdout: None,
                    },
                    calls: Arc::clone(&calls_a),
                }),
            ),
            (
                &p_b,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("beta").unwrap(),
                    bucket: BucketId::try_from("b-b").unwrap(),
                    outcome: LocalOutcome::GateFailed {
                        exit_code: 2,
                        stdout: "major finding".to_owned(),
                        stderr: String::new(),
                        duration_ms: 42,
                    },
                    calls: Arc::clone(&calls_b),
                }),
            ),
        ];

        let report = run_local_with_adapters(&entries, &store, &rt, LocalRunOptions::default())
            .await
            .unwrap();
        assert_eq!(report.exit_code(), exit_code::USAGE_OR_VALIDATION);
        assert_eq!(calls_a.load(Ordering::SeqCst), 1);
        assert_eq!(calls_b.load(Ordering::SeqCst), 1);

        let state = store.load().await.unwrap();
        assert!(state.buckets["b-a"].dispatch_timestamps.is_empty());
        assert_eq!(state.buckets["b-b"].dispatch_timestamps.len(), 1);
        assert_eq!(state.buckets["b-b"].last_succeeded_at, Some(now));
    }

    #[tokio::test]
    async fn completed_reused_and_skipped_release_debit_and_stop_cascade() {
        let dir = tempdir().unwrap();
        let now = utc(2026, 12, 17, 12, 0, 0);
        let rt = runtime(dir.path());

        for (label, reused, review_skipped, expect_debit) in [
            ("fresh", false, false, 1usize),
            ("reused", true, false, 0usize),
            ("skipped", false, true, 0usize),
        ] {
            let state_path = dir.path().join(format!("{label}.json"));
            let store = FileLocalStore::with_clock(&state_path, Arc::new(FixedClock::new(now)));
            let p1 = cmd_profile("b1", Some(1), Some(5), 1, 60, 300);
            let p2 = cmd_profile("b2", Some(1), Some(5), 1, 60, 300);
            let p2_calls = Arc::new(AtomicUsize::new(0));
            let entries: Vec<(&LocalProfileConfig, Box<dyn LocalAdapter>)> = vec![
                (
                    &p1,
                    Box::new(StubAdapter {
                        id: ProviderName::try_from("p1").unwrap(),
                        bucket: BucketId::try_from("b1").unwrap(),
                        outcome: LocalOutcome::Completed {
                            exit_code: 0,
                            stdout: "ok".to_owned(),
                            stderr: String::new(),
                            duration_ms: 10,
                            reused,
                            review_skipped,
                        },
                        calls: Arc::new(AtomicUsize::new(0)),
                    }),
                ),
                (
                    &p2,
                    Box::new(StubAdapter {
                        id: ProviderName::try_from("p2").unwrap(),
                        bucket: BucketId::try_from("b2").unwrap(),
                        outcome: LocalOutcome::Completed {
                            exit_code: 0,
                            stdout: "fallback".to_owned(),
                            stderr: String::new(),
                            duration_ms: 10,
                            reused: false,
                            review_skipped: false,
                        },
                        calls: Arc::clone(&p2_calls),
                    }),
                ),
            ];

            let report = run_local_with_adapters(&entries, &store, &rt, LocalRunOptions::default())
                .await
                .unwrap();
            assert_eq!(report.exit_code(), exit_code::SUCCESS, "case {label}");
            assert_eq!(p2_calls.load(Ordering::SeqCst), 0, "case {label}");
            let state = store.load().await.unwrap();
            assert_eq!(
                state.buckets["b1"].dispatch_timestamps.len(),
                expect_debit,
                "case {label}"
            );
            assert_eq!(
                state.buckets["b1"].monthly_count as usize, expect_debit,
                "case {label}"
            );
        }
    }

    #[tokio::test]
    async fn shared_bucket_rate_limit_skips_second_profile_and_transient_allows_second() {
        let dir = tempdir().unwrap();
        let now = utc(2026, 12, 17, 12, 0, 0);
        let rt = runtime(dir.path());

        // Case 1: first fails transiently -> releases debit -> second sharing same bucket runs and succeeds.
        let s1 = FileLocalStore::with_clock(
            dir.path().join("transient.json"),
            Arc::new(FixedClock::new(now)),
        );
        let p_fast = cmd_profile("shared", Some(1), None, 1, 60, 60);
        let p_deep = cmd_profile("shared", Some(1), None, 1, 60, 900);
        let deep_calls = Arc::new(AtomicUsize::new(0));
        let entries: Vec<(&LocalProfileConfig, Box<dyn LocalAdapter>)> = vec![
            (
                &p_fast,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("fast").unwrap(),
                    bucket: BucketId::try_from("shared").unwrap(),
                    outcome: LocalOutcome::FailedTransient {
                        reason: "hiccup".to_owned(),
                        partial_stdout: None,
                    },
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            ),
            (
                &p_deep,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("deep").unwrap(),
                    bucket: BucketId::try_from("shared").unwrap(),
                    outcome: LocalOutcome::Completed {
                        exit_code: 0,
                        stdout: "done".to_owned(),
                        stderr: String::new(),
                        duration_ms: 5,
                        reused: false,
                        review_skipped: false,
                    },
                    calls: Arc::clone(&deep_calls),
                }),
            ),
        ];
        let report = run_local_with_adapters(&entries, &s1, &rt, LocalRunOptions::default())
            .await
            .unwrap();
        assert_eq!(report.exit_code(), exit_code::SUCCESS);
        assert_eq!(deep_calls.load(Ordering::SeqCst), 1);

        // Case 2: first is rate limited -> puts shared bucket in cooldown -> second is skipped (not executed).
        let s2 = FileLocalStore::with_clock(
            dir.path().join("ratelimit.json"),
            Arc::new(FixedClock::new(now)),
        );
        let deep_calls_2 = Arc::new(AtomicUsize::new(0));
        let entries_2: Vec<(&LocalProfileConfig, Box<dyn LocalAdapter>)> = vec![
            (
                &p_fast,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("fast").unwrap(),
                    bucket: BucketId::try_from("shared").unwrap(),
                    outcome: LocalOutcome::RateLimited {
                        retry_after: None,
                        scope: LimitScope::RollingWindow,
                        reason: "limited".to_owned(),
                    },
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            ),
            (
                &p_deep,
                Box::new(StubAdapter {
                    id: ProviderName::try_from("deep").unwrap(),
                    bucket: BucketId::try_from("shared").unwrap(),
                    outcome: LocalOutcome::Completed {
                        exit_code: 0,
                        stdout: "must not run".to_owned(),
                        stderr: String::new(),
                        duration_ms: 5,
                        reused: false,
                        review_skipped: false,
                    },
                    calls: Arc::clone(&deep_calls_2),
                }),
            ),
        ];
        let report_2 = run_local_with_adapters(&entries_2, &s2, &rt, LocalRunOptions::default())
            .await
            .unwrap();
        assert_eq!(report_2.exit_code(), exit_code::ALL_EXHAUSTED);
        assert_eq!(deep_calls_2.load(Ordering::SeqCst), 0);
        assert!(matches!(
            report_2,
            LocalRunReport::AllExhausted { ref skipped, ref attempts }
                if skipped.len() == 1
                    && skipped[0].profile.as_str() == "deep"
                    && matches!(skipped[0].reason, SkipReason::Cooldown { .. })
                    && attempts.len() == 1
        ));
    }

    #[tokio::test]
    async fn runtime_debug_redacts_env_and_report_serializes_cleanly() {
        let dir = tempdir().unwrap();
        let secret = "sk-runtime-debug-secret";
        let rt = LocalRuntime {
            worktree_root: dir.path().to_path_buf(),
            base_ref: "main".to_owned(),
            head_sha: None,
            repo: None,
            env: Arc::new(MapEnv::from_pairs([("API_KEY", secret)])),
        };
        let debug = format!("{rt:?}");
        assert!(!debug.contains(secret));

        let report = LocalRunReport::DryRunAllExhausted {
            skipped: vec![LocalSkippedProfile {
                profile: ProviderName::try_from("cr").unwrap(),
                bucket: BucketId::try_from("cr").unwrap(),
                reason: SkipReason::Cooldown {
                    kind: CooldownKind::RateLimit,
                    until: utc(2026, 12, 17, 13, 0, 0),
                    reason: Some(CooldownReason::RateLimited),
                },
            }],
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"action\":\"dry_run_all_exhausted\""));
        assert!(json.contains("\"skip_reason\":\"cooldown\""));
    }

    #[test]
    fn retry_after_is_clamped_by_scope() {
        let now = utc(2026, 12, 17, 12, 0, 0);
        let profile = cmd_profile("b", None, None, 1, 60, 300);

        let rolling = compute_cooldown_spec(
            now,
            &profile,
            LimitScope::RollingWindow,
            Some(Duration::from_secs(48 * 3600)),
            "rl",
        )
        .unwrap();
        assert_eq!(rolling.until, now + TimeDelta::hours(24));

        let fair_use = compute_cooldown_spec(
            now,
            &profile,
            LimitScope::FairUse,
            Some(Duration::MAX),
            "fu",
        )
        .unwrap();
        assert_eq!(fair_use.until, now + TimeDelta::hours(24));

        let billing = compute_cooldown_spec(
            now,
            &profile,
            LimitScope::BillingCycle,
            Some(Duration::from_secs(60 * 24 * 3600)),
            "bc",
        )
        .unwrap();
        assert_eq!(billing.until, now + TimeDelta::days(31));
    }
}
