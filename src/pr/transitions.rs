//! Pure, deterministic PR review state-machine transition functions.
//!
//! Zero I/O, zero network calls, zero clock reads, and zero environment reads.
//! Every function operates on an immutable `&PrState` and returns a
//! [`StateUpdate`] carrying `next_state: Option<PrState>`:
//! - On [`TransitionContext::dry_run`], `next_state` is always `None` (no write
//!   emitted, original state untouched).
//! - On [`StateError::BudgetExceeded`] (e.g., when persisting `Submitting`),
//!   `Err` is returned and no state mutation or vendor call occurs.
//! - Every returned `Some(next)` has already had `revision` incremented,
//!   `updated_at` stamped (whole seconds), and [`compact_pr_state`] applied.
//!
//! Covers every row of `docs/design/01-architecture-and-contracts.md` §4.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;

use crate::error::StateError;
use crate::pr::compact::{
    CompactionConfig, CompactionMode, compact_pr_state, compact_pr_state_preserving,
};
use crate::pr::state::{
    AttemptLedgerEntry, AuthorCooldown, BaselineIds, LedgerTerminalState, PendingReceipt,
    PrProviderState, PrState, ReceiptTarget, classify_billing_inactive_reason,
    classify_in_progress_evidence, classify_incomplete_evidence_reason, classify_quota_reason,
    format_attempt_id, is_valid_remote_review_id, ledger_key, normalize_author,
};
use crate::pr::{
    AttemptDisposition, DispatchReport, PrSkipReason, ProbeVerdict, ReconcileSettlement,
    SkippedProvider, TriggerResult,
};
use crate::quota::{
    MonthlyQuotaStatus, ONE_HOUR, QuotaLimits, RollingWindowStatus, SEVEN_DAYS,
    check_monthly_quota, check_rolling_window, compute_rate_limit_until, monthly_window_bounds,
    refund_monthly_credits, remove_one_timestamp, settle_monthly_credits, sync_monthly_window,
    truncate_seconds,
};
use crate::types::{
    AttemptStatus, BreakerScope, CommitSha, CooldownKind, LimitScope, MAX_COOLDOWN_MINUTES,
    PrNumber, ProviderKind, ProviderName, TriggerMode,
};

/// Default per-attempt waiting timeout (`300` s, 5 min) from `02 §3`.
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 300;

/// Default maximum elapsed time after `first_in_progress_at` (`900` s, 15 min) from `02 §3`.
pub const DEFAULT_HARD_TIMEOUT_SECONDS: u64 = 900;

/// Default consecutive provider-wide timeouts before tripping a `Timeout` cooldown.
pub const DEFAULT_TIMEOUT_BREAKER_THRESHOLD: u32 = 3;

/// Default `Timeout` cooldown duration in minutes (`30` min).
pub const DEFAULT_TIMEOUT_COOLDOWN_MINUTES: u64 = 30;

/// Default fallback rate-limit cooldown duration in minutes (`60` min).
pub const DEFAULT_COOLDOWN_MINUTES_FALLBACK: u64 = 60;

/// Routing-level timing and breaker policy (decoupled from TOML config in Slice 1B.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutingPolicy {
    pub sticky_pr_provider: bool,
    pub timeout_seconds: u64,
    pub hard_timeout_seconds: u64,
    pub timeout_breaker_threshold: u32,
    pub timeout_cooldown_minutes: u64,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        Self {
            sticky_pr_provider: true,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            hard_timeout_seconds: DEFAULT_HARD_TIMEOUT_SECONDS,
            timeout_breaker_threshold: DEFAULT_TIMEOUT_BREAKER_THRESHOLD,
            timeout_cooldown_minutes: DEFAULT_TIMEOUT_COOLDOWN_MINUTES,
        }
    }
}

/// Per-provider routing and quota policy (decoupled from TOML config in Slice 1B.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderPolicy {
    pub name: ProviderName,
    pub kind: ProviderKind,
    pub trigger_mode: TriggerMode,
    pub enabled: bool,
    pub breaker_scope: BreakerScope,
    pub cooldown_minutes_fallback: u64,
    pub timeout_seconds: Option<u64>,
    pub limits: QuotaLimits,
}

impl ProviderPolicy {
    /// Returns the provider's effective waiting timeout in seconds.
    #[must_use]
    pub const fn effective_timeout_seconds(&self, routing: &RoutingPolicy) -> u64 {
        match self.timeout_seconds {
            Some(secs) => secs,
            None => routing.timeout_seconds,
        }
    }
}

/// Shared pure-transition execution parameters (injected clock, policy, `dry_run`).
#[derive(Debug, Clone, Copy)]
pub struct TransitionContext<'a> {
    pub configured_providers: &'a BTreeMap<ProviderName, QuotaLimits>,
    pub routing: &'a RoutingPolicy,
    pub compaction: &'a CompactionConfig,
    pub now: DateTime<Utc>,
    pub dry_run: bool,
}

/// Result returned by every pure transition function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateUpdate<T> {
    /// `Some(next)` when a caller should persist `next` (already stamped with
    /// incremented `revision` / whole-second `updated_at` and compacted).
    /// `None` when no state changed or `dry_run` is `true`.
    pub next_state: Option<PrState>,
    pub outcome: T,
}

/// Input to [`select_dispatch_candidate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRequest {
    pub repository_id: u64,
    pub pr_number: PrNumber,
    pub head_sha: CommitSha,
    pub pr_author: String,
    /// `true` for manual dispatches (no `--event-action`), which may retry
    /// providers in `attempted_providers` whose breaker and quota are clear.
    pub manual: bool,
}

/// Read-only candidate selection result for `dispatch` (and `dispatch --dry-run`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchPlan {
    AlreadyPending {
        receipt: PendingReceipt,
    },
    AlreadyCompleted {
        pr_number: PrNumber,
        sha: CommitSha,
        provider: ProviderName,
        would_supersede: Option<PendingReceipt>,
    },
    /// `(pr_number, sha)` previously settled to a terminal non-completed state
    /// (`NoOp` blocks all dispatches; `Uncertain` blocks automatic dispatches).
    TerminalForSha {
        pr_number: PrNumber,
        sha: CommitSha,
        state: LedgerTerminalState,
        would_supersede: Option<PendingReceipt>,
    },
    Selected {
        provider_index: usize,
        provider: ProviderName,
        attempt: u32,
        would_supersede: Option<PendingReceipt>,
        skipped: Vec<SkippedProvider>,
    },
    AllExhausted {
        would_supersede: Option<PendingReceipt>,
        skipped: Vec<SkippedProvider>,
    },
}

impl DispatchPlan {
    /// Converts this read-only plan into a [`DispatchReport`] for `dispatch --dry-run`.
    #[must_use]
    pub fn into_dry_run_report(self) -> DispatchReport {
        match self {
            Self::AlreadyPending { receipt } => DispatchReport::AlreadyPending { receipt },
            Self::AlreadyCompleted {
                pr_number,
                sha,
                provider,
                ..
            } => DispatchReport::AlreadyCompleted {
                pr_number,
                sha,
                provider,
            },
            Self::TerminalForSha {
                pr_number, state, ..
            } => DispatchReport::Skipped {
                pr_number,
                reason: state.as_str().to_owned(),
            },
            Self::Selected {
                provider,
                attempt,
                would_supersede,
                skipped,
                ..
            } => DispatchReport::DryRunSelected {
                provider,
                attempt,
                would_supersede: would_supersede.is_some(),
                skipped,
            },
            Self::AllExhausted { skipped, .. } => DispatchReport::DryRunAllExhausted { skipped },
        }
    }
}

/// Input to [`begin_submit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitRequest {
    pub repository_id: u64,
    pub pr_number: PrNumber,
    pub sha: CommitSha,
    pub pr_author: String,
    pub baselines: BaselineIds,
    pub manual: bool,
}

/// Outcome of [`begin_submit`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeginSubmitOutcome {
    AlreadyPending {
        receipt: PendingReceipt,
    },
    AlreadyCompleted {
        provider: ProviderName,
    },
    TerminalForSha {
        state: LedgerTerminalState,
    },
    Skipped(SkippedProvider),
    /// `dry_run` was `true`: callers must **not** call `trigger()` or save state.
    DryRun {
        provider: ProviderName,
        attempt: u32,
        superseded: Option<PendingReceipt>,
    },
    /// Reservation written into `next_state`; persist `next_state` **before**
    /// invoking the vendor `trigger()`.
    Submitting {
        receipt: PendingReceipt,
        superseded: Option<PendingReceipt>,
    },
}

/// Outcome of [`apply_trigger_result`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerTransition {
    /// Receipt was missing, no longer `Submitting`, or had a different `attempt_id`.
    NoOpStaleReceipt,
    Accepted {
        receipt: PendingReceipt,
    },
    Ambiguous {
        receipt: PendingReceipt,
    },
    Rejected {
        disposition: AttemptDisposition,
        should_cascade: bool,
    },
}

impl TriggerTransition {
    /// Returns `true` iff the dispatch loop should automatically advance to the
    /// next eligible provider.
    #[must_use]
    pub const fn should_cascade(&self) -> bool {
        match self {
            Self::Rejected { should_cascade, .. } => *should_cascade,
            Self::NoOpStaleReceipt | Self::Accepted { .. } | Self::Ambiguous { .. } => false,
        }
    }
}

/// Closed set of reasons [`reconcile_pending`] evicts an active pending receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvictionReason {
    PrClosed,
    PrMerged,
    HeadShaChanged,
    SkipRuleMatched,
    ProviderRemoved,
    ProviderDisabled,
    ProviderKindChanged,
}

impl EvictionReason {
    /// Returns the canonical snake_case reason string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrClosed => "pr_closed",
            Self::PrMerged => "pr_merged",
            Self::HeadShaChanged => "head_sha_changed",
            Self::SkipRuleMatched => "skip_rule_matched",
            Self::ProviderRemoved => "provider_removed",
            Self::ProviderDisabled => "provider_disabled",
            Self::ProviderKindChanged => "provider_kind_changed",
        }
    }
}

/// Event fed into [`reconcile_pending`].
///
/// [`fmt::Debug`] emits only classified `incomplete_evidence_reason` phrases.
#[derive(Clone, PartialEq, Eq)]
pub enum ReconcileEvent {
    /// Live PR or config check invalidated the pending receipt.
    Evict { reason: EvictionReason },
    /// A trusted comment marker matching `(receipt.provider, receipt.sha, receipt.attempt)`
    /// was discovered while reconciling a `Submitting` or `Unconfirmed` receipt.
    TrustedMarkerFound {
        comment_id: u64,
        created_at: DateTime<Utc>,
    },
    /// Synchronous verdict returned by `PrAdapter::probe`.
    Probed {
        verdict: ProbeVerdict,
        /// `Some(reason)` when at least one source declared in
        /// `EvidenceRequirements` was truncated, missing, or `FailedTransient`.
        incomplete_evidence_reason: Option<String>,
    },
}

impl fmt::Debug for ReconcileEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Evict { reason } => f.debug_struct("Evict").field("reason", reason).finish(),
            Self::TrustedMarkerFound {
                comment_id,
                created_at,
            } => f
                .debug_struct("TrustedMarkerFound")
                .field("comment_id", comment_id)
                .field("created_at", created_at)
                .finish(),
            Self::Probed {
                verdict,
                incomplete_evidence_reason,
            } => f
                .debug_struct("Probed")
                .field("verdict", verdict)
                .field(
                    "incomplete_evidence_reason",
                    &incomplete_evidence_reason
                        .as_deref()
                        .map(classify_incomplete_evidence_reason),
                )
                .finish(),
        }
    }
}

/// Outcome of [`reconcile_pending`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileTransition {
    pub settlement: ReconcileSettlement,
    /// `true` iff the caller should automatically cascade to the next eligible provider.
    pub should_cascade: bool,
    /// `true` iff an active receipt existed for `pr_number` but did not match
    /// the supplied [`ReceiptTarget`], so the event was ignored as a stale replay.
    pub stale_receipt: bool,
}

/// Trusted marker parsed from a PR comment for crash-recovery adoption (`01 §4` step 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanedMarker {
    pub repository_id: u64,
    pub pr_number: PrNumber,
    pub sha: CommitSha,
    /// `None` corresponds to a `provider=none` exhaustion comment marker.
    pub provider: Option<ProviderName>,
    pub attempt: u32,
    pub comment_id: u64,
    pub created_at: DateTime<Utc>,
    pub pr_author: String,
}

/// Outcome of [`adopt_orphaned_marker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptMarkerOutcome {
    Adopted { receipt: PendingReceipt },
    ExhaustedNotifiedRecorded,
    AlreadyPending { receipt: PendingReceipt },
    Ignored { reason: &'static str },
}

/// Options controlling [`reset_providers`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PrResetOptions {
    /// Limit reset to a single provider when `Some`; otherwise reset all providers.
    pub provider: Option<ProviderName>,
    /// Also clear matching active `pending_dispatches` (keeping debits
    /// conservatively) and advance `cleared_before_attempt["<pr>:<sha>"]` only
    /// for the cleared provider(s).
    pub clear_pending: bool,
}

/// Summary of mutations performed by [`reset_providers`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PrResetSummary {
    pub cleared_breakers: BTreeSet<ProviderName>,
    pub cleared_pending: Vec<PendingReceipt>,
}

impl PrResetSummary {
    /// Returns `true` if any breaker or pending receipt was cleared.
    #[must_use]
    pub fn changed(&self) -> bool {
        !self.cleared_breakers.is_empty() || !self.cleared_pending.is_empty()
    }
}

/// Derives the sticky provider for `pr_number` from the newest completed
/// `attempt_ledger` entry (breaking ties by `sha` descending).
#[must_use]
pub fn derived_sticky_provider(state: &PrState, pr_number: PrNumber) -> Option<&ProviderName> {
    state
        .attempt_ledger
        .iter()
        .filter(|entry| entry.pr_number == pr_number)
        .filter_map(|entry| {
            entry
                .completed_provider
                .as_ref()
                .map(|provider| ((truncate_seconds(entry.updated_at), &entry.sha), provider))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, provider)| provider)
}

/// Checks whether `policy` is ready to dispatch a review for `pr_author` at
/// `now` without mutating `state`.
pub fn check_provider_readiness(
    state: &PrState,
    policy: &ProviderPolicy,
    pr_author: &str,
    now: DateTime<Utc>,
) -> Result<(), PrSkipReason> {
    if !policy.enabled {
        return Err(PrSkipReason::Disabled);
    }

    let now_sec = truncate_seconds(now);
    let entry = state.providers.get(&policy.name);

    if let Some(p) = entry {
        if let Some(until) = p.cooldown_until
            && truncate_seconds(until) > now_sec
        {
            return Err(PrSkipReason::Cooldown {
                cooldown_kind: p.cooldown_kind.unwrap_or(CooldownKind::RateLimit),
                until: truncate_seconds(until),
                reason: p.cooldown_reason.clone(),
            });
        }
        if let Some(until) = p.exhausted_until
            && truncate_seconds(until) > now_sec
        {
            return Err(PrSkipReason::BillingCycleExhausted {
                until: truncate_seconds(until),
                reason: p.exhausted_reason.clone(),
            });
        }
        let author = normalize_author(pr_author);
        if let Some(ac) = p.author_cooldowns.get(&author)
            && truncate_seconds(ac.cooldown_until) > now_sec
        {
            return Err(PrSkipReason::AuthorCooldown {
                until: truncate_seconds(ac.cooldown_until),
                reason: ac.reason.clone(),
            });
        }
    }

    let timestamps: &[DateTime<Utc>] = entry.map_or(&[], |p| p.dispatch_timestamps.as_slice());

    if let Some(cap) = policy.limits.hourly_cap
        && let RollingWindowStatus::Exhausted {
            count,
            cap,
            ready_at,
        } = check_rolling_window(timestamps, now_sec, ONE_HOUR, cap)
    {
        return Err(PrSkipReason::HourlyCapExceeded {
            count,
            cap,
            ready_at,
        });
    }

    if let Some(cap) = policy.limits.rolling_7d_cap
        && let RollingWindowStatus::Exhausted {
            count,
            cap,
            ready_at,
        } = check_rolling_window(timestamps, now_sec, SEVEN_DAYS, cap)
    {
        return Err(PrSkipReason::Rolling7dCapExceeded {
            count,
            cap,
            ready_at,
        });
    }

    let (monthly_window_start, monthly_count) =
        entry.map_or((None, 0), |p| (p.monthly_window_start, p.monthly_count));

    if let MonthlyQuotaStatus::Exhausted {
        used,
        cap,
        ready_at,
    } = check_monthly_quota(
        monthly_window_start,
        monthly_count,
        now_sec,
        policy.limits.monthly_cap,
        policy.limits.reset_day,
        policy.limits.credits_per_dispatch.get(),
    ) {
        return Err(PrSkipReason::MonthlyCapExceeded {
            used,
            cap,
            ready_at,
        });
    }

    Ok(())
}

/// Evaluates candidate provider order and readiness without mutating `state`
/// (`01 §4` dispatch ordering steps 3, 4, and 6).
///
/// Promotes the derived sticky provider to the front of candidate evaluation
/// when `routing.sticky_pr_provider` is `true` and that provider is ready.
pub fn select_dispatch_candidate(
    state: &PrState,
    req: &DispatchRequest,
    policies: &[ProviderPolicy],
    routing: &RoutingPolicy,
    now: DateTime<Utc>,
) -> Result<DispatchPlan, StateError> {
    state.verify_repository_id(req.repository_id)?;

    let would_supersede = match state.pending_dispatches.get(&req.pr_number) {
        Some(existing) if existing.sha == req.head_sha => {
            return Ok(DispatchPlan::AlreadyPending {
                receipt: existing.clone(),
            });
        }
        Some(existing) => Some(existing.clone()),
        None => None,
    };

    let ledger = state.ledger_entry(req.pr_number, &req.head_sha);
    if let Some(provider) = ledger.and_then(|e| e.completed_provider.clone()) {
        return Ok(DispatchPlan::AlreadyCompleted {
            pr_number: req.pr_number,
            sha: req.head_sha.clone(),
            provider,
            would_supersede,
        });
    }
    if let Some(terminal) = ledger.and_then(|e| e.terminal_state)
        && is_terminal_blocked(terminal, req.manual)
    {
        return Ok(DispatchPlan::TerminalForSha {
            pr_number: req.pr_number,
            sha: req.head_sha.clone(),
            state: terminal,
            would_supersede,
        });
    }

    let now_sec = truncate_seconds(now);
    let next_attempt = ledger
        .map_or(0, |e| e.last_attempt)
        .checked_add(1)
        .ok_or_else(|| invalid_state("attempt counter overflow"))?;

    let sticky = routing
        .sticky_pr_provider
        .then(|| derived_sticky_provider(state, req.pr_number))
        .flatten();

    // Check sticky provider first only if it is eligible and ready, so we do
    // not perturb `skipped` ordering when the sticky provider is unavailable.
    if let Some(sticky_name) = sticky
        && let Some((idx, policy)) = policies
            .iter()
            .enumerate()
            .find(|(_, p)| &p.name == sticky_name)
    {
        let already_attempted = !req.manual
            && ledger.is_some_and(|e| e.attempted_providers.iter().any(|p| p == &policy.name));
        if !already_attempted
            && check_provider_readiness(state, policy, &req.pr_author, now_sec).is_ok()
        {
            return Ok(DispatchPlan::Selected {
                provider_index: idx,
                provider: policy.name.clone(),
                attempt: next_attempt,
                would_supersede,
                skipped: Vec::new(),
            });
        }
    }

    let mut skipped = Vec::new();
    for (idx, policy) in policies.iter().enumerate() {
        if !policy.enabled {
            skipped.push(SkippedProvider {
                provider: policy.name.clone(),
                reason: PrSkipReason::Disabled,
            });
            continue;
        }
        if !req.manual
            && ledger.is_some_and(|e| e.attempted_providers.iter().any(|p| p == &policy.name))
        {
            skipped.push(SkippedProvider {
                provider: policy.name.clone(),
                reason: PrSkipReason::AlreadyAttempted,
            });
            continue;
        }
        match check_provider_readiness(state, policy, &req.pr_author, now_sec) {
            Ok(()) => {
                return Ok(DispatchPlan::Selected {
                    provider_index: idx,
                    provider: policy.name.clone(),
                    attempt: next_attempt,
                    would_supersede,
                    skipped,
                });
            }
            Err(reason) => {
                skipped.push(SkippedProvider {
                    provider: policy.name.clone(),
                    reason,
                });
            }
        }
    }

    Ok(DispatchPlan::AllExhausted {
        would_supersede,
        skipped,
    })
}

/// Reserves quota once and builds the durable `Submitting` receipt saved
/// **before** invoking `PrAdapter::trigger` (`01 §4` rows 1–2).
///
/// Checks storage budget with [`CompactionMode::ReserveSubmitting`]
/// (`max_bytes - reserve_headroom_bytes`). If compaction fails with
/// [`StateError::BudgetExceeded`], `Err` is returned and callers must **not**
/// invoke `trigger()`.
pub fn begin_submit(
    state: &PrState,
    req: &SubmitRequest,
    policy: &ProviderPolicy,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<BeginSubmitOutcome>, StateError> {
    state.verify_repository_id(req.repository_id)?;
    if policy.kind.is_local() {
        return Err(invalid_state(
            "pending receipt provider_kind must be a remote PR provider kind",
        ));
    }

    let superseded = match state.pending_dispatches.get(&req.pr_number) {
        Some(existing) if existing.sha == req.sha => {
            return Ok(StateUpdate {
                next_state: None,
                outcome: BeginSubmitOutcome::AlreadyPending {
                    receipt: existing.clone(),
                },
            });
        }
        Some(existing) => Some(existing.clone()),
        None => None,
    };

    let ledger = state.ledger_entry(req.pr_number, &req.sha);
    if let Some(provider) = ledger.and_then(|e| e.completed_provider.clone()) {
        return Ok(StateUpdate {
            next_state: None,
            outcome: BeginSubmitOutcome::AlreadyCompleted { provider },
        });
    }
    if let Some(terminal) = ledger.and_then(|e| e.terminal_state)
        && is_terminal_blocked(terminal, req.manual)
    {
        return Ok(StateUpdate {
            next_state: None,
            outcome: BeginSubmitOutcome::TerminalForSha { state: terminal },
        });
    }
    if !req.manual
        && ledger.is_some_and(|e| e.attempted_providers.iter().any(|p| p == &policy.name))
    {
        return Ok(StateUpdate {
            next_state: None,
            outcome: BeginSubmitOutcome::Skipped(SkippedProvider {
                provider: policy.name.clone(),
                reason: PrSkipReason::AlreadyAttempted,
            }),
        });
    }

    let now_sec = truncate_seconds(ctx.now);
    if let Err(reason) = check_provider_readiness(state, policy, &req.pr_author, now_sec) {
        return Ok(StateUpdate {
            next_state: None,
            outcome: BeginSubmitOutcome::Skipped(SkippedProvider {
                provider: policy.name.clone(),
                reason,
            }),
        });
    }

    let attempt = ledger
        .map_or(0, |e| e.last_attempt)
        .checked_add(1)
        .ok_or_else(|| invalid_state("attempt counter overflow"))?;

    if ctx.dry_run {
        return Ok(StateUpdate {
            next_state: None,
            outcome: BeginSubmitOutcome::DryRun {
                provider: policy.name.clone(),
                attempt,
                superseded,
            },
        });
    }

    let mut next = state.clone();
    if next.revision == 0 {
        next.repository_id = req.repository_id;
    }

    let (charged_window_start, charged_credits) = {
        let provider = next.providers.entry(policy.name.clone()).or_default();
        let debit_result = if let Some(cap) = policy.limits.monthly_cap {
            let debit = policy.limits.credits_per_dispatch.get();
            let Some((start, _end)) = sync_monthly_window(
                &mut provider.monthly_window_start,
                &mut provider.monthly_count,
                now_sec,
                Some(cap),
                policy.limits.reset_day,
            ) else {
                return Ok(StateUpdate {
                    next_state: None,
                    outcome: BeginSubmitOutcome::Skipped(SkippedProvider {
                        provider: policy.name.clone(),
                        reason: PrSkipReason::MonthlyCapExceeded {
                            used: provider.monthly_count,
                            cap,
                            ready_at: None,
                        },
                    }),
                });
            };
            let Some(new_count) = provider
                .monthly_count
                .checked_add(debit)
                .filter(|&sum| sum <= cap.get())
            else {
                return Ok(StateUpdate {
                    next_state: None,
                    outcome: BeginSubmitOutcome::Skipped(SkippedProvider {
                        provider: policy.name.clone(),
                        reason: PrSkipReason::MonthlyCapExceeded {
                            used: provider.monthly_count,
                            cap,
                            ready_at: None,
                        },
                    }),
                });
            };
            provider.monthly_count = new_count;
            (Some(start), debit)
        } else {
            (None, 0)
        };
        provider.dispatch_timestamps.push(now_sec);
        provider.last_dispatched_at = Some(now_sec);
        debit_result
    };

    upsert_ledger_attempt(
        &mut next,
        req.pr_number,
        &req.sha,
        &policy.name,
        attempt,
        now_sec,
    );

    let receipt = PendingReceipt {
        attempt_id: format_attempt_id(req.pr_number, &req.sha, attempt),
        pr_number: req.pr_number,
        sha: req.sha.clone(),
        provider: policy.name.clone(),
        provider_kind: policy.kind,
        trigger_mode: policy.trigger_mode,
        attempt,
        status: AttemptStatus::Submitting,
        pr_author: normalize_author(&req.pr_author),
        dispatched_at: now_sec,
        first_in_progress_at: None,
        trigger_comment_id: None,
        baseline_check_run_id: req.baselines.check_run_id,
        baseline_status_id: req.baselines.status_id,
        baseline_review_id: req.baselines.review_id,
        remote_review_id: None,
        charged_window_start,
        charged_credits,
        reservation_settled: false,
    };
    next.pending_dispatches
        .insert(req.pr_number, receipt.clone());

    finalize_update(
        next,
        BeginSubmitOutcome::Submitting {
            receipt,
            superseded,
        },
        CompactionMode::ReserveSubmitting,
        ctx,
    )
}

/// Applies the result of `PrAdapter::trigger` to an active `Submitting` receipt
/// matching `target` (`01 §4` rows 3–8).
///
/// Idempotent on stale, missing, non-`Submitting`, or mismatched receipt
/// identities (returns [`TriggerTransition::NoOpStaleReceipt`] with
/// `next_state = None`).
pub fn apply_trigger_result(
    state: &PrState,
    pr_number: PrNumber,
    target: ReceiptTarget<'_>,
    result: &TriggerResult,
    policy: &ProviderPolicy,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<TriggerTransition>, StateError> {
    let Some(existing) = state.pending_dispatches.get(&pr_number) else {
        return Ok(StateUpdate {
            next_state: None,
            outcome: TriggerTransition::NoOpStaleReceipt,
        });
    };
    if existing.status != AttemptStatus::Submitting || existing.target() != target {
        return Ok(StateUpdate {
            next_state: None,
            outcome: TriggerTransition::NoOpStaleReceipt,
        });
    }
    if policy.name != existing.provider {
        return Err(invalid_state(
            "trigger policy provider does not match receipt provider",
        ));
    }

    let now_sec = truncate_seconds(ctx.now);
    let mut next = state.clone();

    match result {
        TriggerResult::Accepted {
            trigger_comment_id,
            dispatched_at_override,
            remote_review_id,
        } => {
            if let Some(rid) = remote_review_id
                && !is_valid_remote_review_id(rid)
            {
                return Err(invalid_state(
                    "pending receipt remote_review_id must be non-empty ASCII without whitespace and at most 160 characters",
                ));
            }
            let (provider_name, old_ts, new_ts, settled, updated_receipt) = {
                let receipt = next
                    .pending_dispatches
                    .get_mut(&pr_number)
                    .expect("checked present");
                receipt.status = AttemptStatus::Pending;
                if let Some(cid) = trigger_comment_id {
                    receipt.trigger_comment_id = Some(*cid);
                }
                if let Some(rid) = remote_review_id {
                    receipt.remote_review_id = Some(rid.clone());
                }
                let old_ts = receipt.dispatched_at;
                let new_ts = dispatched_at_override
                    .map(truncate_seconds)
                    .unwrap_or(old_ts);
                receipt.dispatched_at = new_ts;
                (
                    receipt.provider.clone(),
                    old_ts,
                    new_ts,
                    receipt.reservation_settled,
                    receipt.clone(),
                )
            };
            if !settled {
                realign_dispatch_timestamp(&mut next, &provider_name, old_ts, new_ts);
            }
            finalize_update(
                next,
                TriggerTransition::Accepted {
                    receipt: updated_receipt,
                },
                CompactionMode::Standard,
                ctx,
            )
        }
        TriggerResult::Ambiguous { .. } => {
            let updated_receipt = {
                let receipt = next
                    .pending_dispatches
                    .get_mut(&pr_number)
                    .expect("checked present");
                receipt.status = AttemptStatus::Unconfirmed;
                receipt.clone()
            };
            finalize_update(
                next,
                TriggerTransition::Ambiguous {
                    receipt: updated_receipt,
                },
                CompactionMode::Standard,
                ctx,
            )
        }
        TriggerResult::Rejected(disposition) => {
            let mut receipt = next
                .pending_dispatches
                .remove(&pr_number)
                .expect("checked present");
            let should_cascade =
                settle_disposition(&mut next, &mut receipt, disposition, policy, now_sec);
            finalize_update(
                next,
                TriggerTransition::Rejected {
                    disposition: disposition.sanitized(),
                    should_cascade,
                },
                CompactionMode::Standard,
                ctx,
            )
        }
    }
}

/// Applies a single reconciliation event to the pending receipt for `pr_number`
/// matching `target` (`01 §4` rows 9–22).
///
/// If no receipt exists or the active receipt does not match `target`, returns
/// `ReconcileSettlement::NoPending` with `next_state = None` (setting
/// `stale_receipt = true` when a different active receipt is present) before
/// applying any eviction, accounting, or breaker update.
///
/// Timeout boundaries use `>=`: elapsed `timeout - 1` is still within timeout;
/// elapsed `timeout` is past timeout.
pub fn reconcile_pending(
    state: &PrState,
    pr_number: PrNumber,
    target: ReceiptTarget<'_>,
    event: &ReconcileEvent,
    policy: Option<&ProviderPolicy>,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<ReconcileTransition>, StateError> {
    let Some(existing) = state.pending_dispatches.get(&pr_number) else {
        return Ok(StateUpdate {
            next_state: None,
            outcome: ReconcileTransition {
                settlement: ReconcileSettlement::NoPending,
                should_cascade: false,
                stale_receipt: false,
            },
        });
    };
    if existing.target() != target {
        return Ok(StateUpdate {
            next_state: None,
            outcome: ReconcileTransition {
                settlement: ReconcileSettlement::NoPending,
                should_cascade: false,
                stale_receipt: true,
            },
        });
    }

    let now_sec = truncate_seconds(ctx.now);

    if let ReconcileEvent::Evict { reason } = event {
        return evict_pending(state, pr_number, *reason, ctx);
    }

    // Defense in depth for row 13: evict if provider was removed, disabled, or
    // replaced with a different provider_kind under the same name. Reject a
    // caller-supplied policy whose name does not match the targeted receipt.
    let policy = match policy {
        None => return evict_pending(state, pr_number, EvictionReason::ProviderRemoved, ctx),
        Some(p) if p.name != existing.provider => {
            return Err(invalid_state(
                "reconcile policy provider does not match receipt provider",
            ));
        }
        Some(p) if !p.enabled => {
            return evict_pending(state, pr_number, EvictionReason::ProviderDisabled, ctx);
        }
        Some(p) if p.kind != existing.provider_kind => {
            return evict_pending(state, pr_number, EvictionReason::ProviderKindChanged, ctx);
        }
        Some(p) => p,
    };

    let elapsed_seconds = elapsed_secs(existing.dispatched_at, now_sec);

    match event {
        ReconcileEvent::Evict { .. } => unreachable!("handled above"),
        ReconcileEvent::TrustedMarkerFound {
            comment_id,
            created_at,
        } => {
            let cleared =
                state.cleared_before_attempt(&existing.provider, existing.pr_number, &existing.sha);
            if existing.attempt <= cleared || existing.status == AttemptStatus::Pending {
                return Ok(StateUpdate {
                    next_state: None,
                    outcome: ReconcileTransition {
                        settlement: ReconcileSettlement::Waiting {
                            pr_number: existing.pr_number,
                            sha: existing.sha.clone(),
                            provider: existing.provider.clone(),
                            elapsed_seconds,
                        },
                        should_cascade: false,
                        stale_receipt: false,
                    },
                });
            }
            let mut next = state.clone();
            let (provider_name, old_ts, new_ts, settled, adopted_receipt) = {
                let receipt = next
                    .pending_dispatches
                    .get_mut(&pr_number)
                    .expect("checked present");
                receipt.status = AttemptStatus::Pending;
                receipt.trigger_comment_id = Some(*comment_id);
                let old_ts = receipt.dispatched_at;
                let new_ts = truncate_seconds(*created_at);
                receipt.dispatched_at = new_ts;
                (
                    receipt.provider.clone(),
                    old_ts,
                    new_ts,
                    receipt.reservation_settled,
                    receipt.clone(),
                )
            };
            if !settled {
                realign_dispatch_timestamp(&mut next, &provider_name, old_ts, new_ts);
            }
            finalize_update(
                next,
                ReconcileTransition {
                    settlement: ReconcileSettlement::Adopted {
                        receipt: adopted_receipt,
                    },
                    should_cascade: false,
                    stale_receipt: false,
                },
                CompactionMode::Standard,
                ctx,
            )
        }
        ReconcileEvent::Probed {
            verdict,
            incomplete_evidence_reason,
        } => {
            let provider_timeout = policy.effective_timeout_seconds(ctx.routing);
            let hard_timeout = ctx.routing.hard_timeout_seconds;
            let defer_ceiling = provider_timeout.saturating_add(hard_timeout);

            match verdict {
                // Rows 11 and 16–20: resolved disposition for any status.
                ProbeVerdict::Resolved(disposition) => {
                    let mut next = state.clone();
                    let mut receipt = next
                        .pending_dispatches
                        .remove(&pr_number)
                        .expect("checked present");
                    let should_cascade =
                        settle_disposition(&mut next, &mut receipt, disposition, policy, now_sec);
                    finalize_update(
                        next,
                        ReconcileTransition {
                            settlement: ReconcileSettlement::Resolved {
                                pr_number: receipt.pr_number,
                                sha: receipt.sha,
                                provider: receipt.provider,
                                disposition: disposition.sanitized(),
                            },
                            should_cascade,
                            stale_receipt: false,
                        },
                        CompactionMode::Standard,
                        ctx,
                    )
                }
                // Rows 10 and 15 (plus hard_timeout guard once in progress).
                ProbeVerdict::InProgress { evidence } => {
                    if matches!(
                        existing.status,
                        AttemptStatus::Submitting | AttemptStatus::Unconfirmed
                    ) {
                        let mut next = state.clone();
                        let receipt = next
                            .pending_dispatches
                            .get_mut(&pr_number)
                            .expect("checked present");
                        receipt.status = AttemptStatus::Pending;
                        if receipt.first_in_progress_at.is_none() {
                            receipt.first_in_progress_at = Some(now_sec);
                        }
                        let sha = receipt.sha.clone();
                        let provider = receipt.provider.clone();
                        return finalize_update(
                            next,
                            ReconcileTransition {
                                settlement: ReconcileSettlement::InProgress {
                                    pr_number,
                                    sha,
                                    provider,
                                    evidence: classify_in_progress_evidence(evidence).to_owned(),
                                },
                                should_cascade: false,
                                stale_receipt: false,
                            },
                            CompactionMode::Standard,
                            ctx,
                        );
                    }

                    match existing.first_in_progress_at {
                        None => {
                            let mut next = state.clone();
                            let receipt = next
                                .pending_dispatches
                                .get_mut(&pr_number)
                                .expect("checked present");
                            receipt.first_in_progress_at = Some(now_sec);
                            let sha = receipt.sha.clone();
                            let provider = receipt.provider.clone();
                            finalize_update(
                                next,
                                ReconcileTransition {
                                    settlement: ReconcileSettlement::InProgress {
                                        pr_number,
                                        sha,
                                        provider,
                                        evidence: classify_in_progress_evidence(evidence)
                                            .to_owned(),
                                    },
                                    should_cascade: false,
                                    stale_receipt: false,
                                },
                                CompactionMode::Standard,
                                ctx,
                            )
                        }
                        Some(fip) if elapsed_secs(fip, now_sec) < hard_timeout => Ok(StateUpdate {
                            next_state: None,
                            outcome: ReconcileTransition {
                                settlement: ReconcileSettlement::InProgress {
                                    pr_number: existing.pr_number,
                                    sha: existing.sha.clone(),
                                    provider: existing.provider.clone(),
                                    evidence: classify_in_progress_evidence(evidence).to_owned(),
                                },
                                should_cascade: false,
                                stale_receipt: false,
                            },
                        }),
                        Some(_) => handle_pending_timeout(
                            state,
                            pr_number,
                            elapsed_seconds,
                            defer_ceiling,
                            incomplete_evidence_reason.as_deref(),
                            ctx,
                        ),
                    }
                }
                // Rows 12, 14, 21, and 22.
                ProbeVerdict::Waiting => {
                    if matches!(
                        existing.status,
                        AttemptStatus::Submitting | AttemptStatus::Unconfirmed
                    ) {
                        if elapsed_seconds < provider_timeout {
                            return Ok(StateUpdate {
                                next_state: None,
                                outcome: ReconcileTransition {
                                    settlement: ReconcileSettlement::Waiting {
                                        pr_number: existing.pr_number,
                                        sha: existing.sha.clone(),
                                        provider: existing.provider.clone(),
                                        elapsed_seconds,
                                    },
                                    should_cascade: false,
                                    stale_receipt: false,
                                },
                            });
                        }
                        // Row 12: remove as Uncertain, keep reservation, no breaker, no cascade.
                        let mut next = state.clone();
                        let receipt = next
                            .pending_dispatches
                            .remove(&pr_number)
                            .expect("checked present");
                        record_ledger_terminal_state(
                            &mut next,
                            receipt.pr_number,
                            &receipt.sha,
                            &receipt.provider,
                            receipt.attempt,
                            LedgerTerminalState::Uncertain,
                            now_sec,
                        );
                        return finalize_update(
                            next,
                            ReconcileTransition {
                                settlement: ReconcileSettlement::Resolved {
                                    pr_number: receipt.pr_number,
                                    sha: receipt.sha,
                                    provider: receipt.provider,
                                    disposition: AttemptDisposition::Uncertain {
                                        reason: "unconfirmed_submission_timeout".to_owned(),
                                    },
                                },
                                should_cascade: false,
                                stale_receipt: false,
                            },
                            CompactionMode::Standard,
                            ctx,
                        );
                    }

                    let is_timed_out = match existing.first_in_progress_at {
                        Some(fip) => elapsed_secs(fip, now_sec) >= hard_timeout,
                        None => elapsed_seconds >= provider_timeout,
                    };
                    if !is_timed_out {
                        return Ok(StateUpdate {
                            next_state: None,
                            outcome: ReconcileTransition {
                                settlement: ReconcileSettlement::Waiting {
                                    pr_number: existing.pr_number,
                                    sha: existing.sha.clone(),
                                    provider: existing.provider.clone(),
                                    elapsed_seconds,
                                },
                                should_cascade: false,
                                stale_receipt: false,
                            },
                        });
                    }

                    handle_pending_timeout(
                        state,
                        pr_number,
                        elapsed_seconds,
                        defer_ceiling,
                        incomplete_evidence_reason.as_deref(),
                        ctx,
                    )
                }
            }
        }
    }
}

/// Adopts an orphaned trusted comment marker when `pending_dispatches[pr]` is
/// absent (e.g., after a cascade crash or fresh state; `01 §4` step 5).
///
/// Adopted receipts carry `reservation_settled = true` and `charged_credits = 0`
/// because no quota reservation was debited by this adoption, preventing a
/// subsequent rejection from refunding an unrelated dispatch's debit.
pub fn adopt_orphaned_marker(
    state: &PrState,
    marker: &OrphanedMarker,
    policy: Option<&ProviderPolicy>,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<AdoptMarkerOutcome>, StateError> {
    state.verify_repository_id(marker.repository_id)?;
    if marker.attempt == 0 {
        return Ok(StateUpdate {
            next_state: None,
            outcome: AdoptMarkerOutcome::Ignored {
                reason: "invalid_attempt_zero",
            },
        });
    }

    let now_sec = truncate_seconds(ctx.now);

    let Some(provider_name) = &marker.provider else {
        // `provider=none` exhaustion marker sets `exhausted_notified = true`.
        let update = mark_exhausted_notified(
            state,
            marker.repository_id,
            marker.pr_number,
            &marker.sha,
            ctx,
        )?;
        let outcome = if update.outcome {
            AdoptMarkerOutcome::ExhaustedNotifiedRecorded
        } else {
            AdoptMarkerOutcome::Ignored {
                reason: "already_exhausted_notified",
            }
        };
        return Ok(StateUpdate {
            next_state: update.next_state,
            outcome,
        });
    };

    if let Some(existing) = state.pending_dispatches.get(&marker.pr_number)
        && existing.sha == marker.sha
    {
        return Ok(StateUpdate {
            next_state: None,
            outcome: AdoptMarkerOutcome::AlreadyPending {
                receipt: existing.clone(),
            },
        });
    }

    let cleared = state.cleared_before_attempt(provider_name, marker.pr_number, &marker.sha);
    if marker.attempt <= cleared {
        return Ok(StateUpdate {
            next_state: None,
            outcome: AdoptMarkerOutcome::Ignored {
                reason: "cleared_before_attempt",
            },
        });
    }

    if let Some(entry) = state.ledger_entry(marker.pr_number, &marker.sha) {
        if entry.completed_provider.is_some() {
            return Ok(StateUpdate {
                next_state: None,
                outcome: AdoptMarkerOutcome::Ignored {
                    reason: "already_completed",
                },
            });
        }
        if entry.terminal_state.is_some() {
            return Ok(StateUpdate {
                next_state: None,
                outcome: AdoptMarkerOutcome::Ignored {
                    reason: "already_terminal",
                },
            });
        }
        if entry.attempted_providers.iter().any(|p| p == provider_name) {
            return Ok(StateUpdate {
                next_state: None,
                outcome: AdoptMarkerOutcome::Ignored {
                    reason: "already_attempted",
                },
            });
        }
    }

    let Some(policy) = policy else {
        return Ok(StateUpdate {
            next_state: None,
            outcome: AdoptMarkerOutcome::Ignored {
                reason: "provider_not_configured",
            },
        });
    };
    if &policy.name != provider_name || policy.kind.is_local() {
        return Ok(StateUpdate {
            next_state: None,
            outcome: AdoptMarkerOutcome::Ignored {
                reason: "provider_policy_mismatch",
            },
        });
    }

    let mut next = state.clone();
    if next.revision == 0 {
        next.repository_id = marker.repository_id;
    }

    upsert_ledger_attempt(
        &mut next,
        marker.pr_number,
        &marker.sha,
        provider_name,
        marker.attempt,
        now_sec,
    );

    let receipt = PendingReceipt {
        attempt_id: format_attempt_id(marker.pr_number, &marker.sha, marker.attempt),
        pr_number: marker.pr_number,
        sha: marker.sha.clone(),
        provider: provider_name.clone(),
        provider_kind: policy.kind,
        trigger_mode: policy.trigger_mode,
        attempt: marker.attempt,
        status: AttemptStatus::Pending,
        pr_author: normalize_author(&marker.pr_author),
        dispatched_at: truncate_seconds(marker.created_at),
        first_in_progress_at: None,
        trigger_comment_id: Some(marker.comment_id),
        baseline_check_run_id: None,
        baseline_status_id: None,
        baseline_review_id: None,
        remote_review_id: None,
        charged_window_start: None,
        charged_credits: 0,
        reservation_settled: true,
    };
    next.pending_dispatches
        .insert(marker.pr_number, receipt.clone());

    finalize_update(
        next,
        AdoptMarkerOutcome::Adopted { receipt },
        CompactionMode::Standard,
        ctx,
    )
}

/// Records `exhausted_notified = true` on `attempt_ledger[(pr_number, sha)]`.
///
/// Returns `outcome = false` and `next_state = None` if already notified.
pub fn mark_exhausted_notified(
    state: &PrState,
    repository_id: u64,
    pr_number: PrNumber,
    sha: &CommitSha,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<bool>, StateError> {
    state.verify_repository_id(repository_id)?;
    if state
        .ledger_entry(pr_number, sha)
        .is_some_and(|e| e.exhausted_notified)
    {
        return Ok(StateUpdate {
            next_state: None,
            outcome: false,
        });
    }
    let now_sec = truncate_seconds(ctx.now);
    let mut next = state.clone();
    if next.revision == 0 {
        next.repository_id = repository_id;
    }
    match next.ledger_entry_mut(pr_number, sha) {
        Some(entry) => {
            entry.exhausted_notified = true;
            entry.updated_at = now_sec;
        }
        None => {
            next.attempt_ledger.push(AttemptLedgerEntry {
                pr_number,
                sha: sha.clone(),
                last_attempt: 0,
                attempted_providers: Vec::new(),
                completed_provider: None,
                terminal_state: None,
                exhausted_notified: true,
                updated_at: now_sec,
            });
        }
    }
    finalize_update(next, true, CompactionMode::Standard, ctx)
}

/// Removes a superseded pending receipt for `pr_number` when its SHA differs
/// from `new_sha` (keeping reservation conservatively, no breaker trip).
///
/// Useful when a force-push lands on an `AlreadyCompleted` or `AllExhausted` SHA.
pub fn evict_superseded_pending(
    state: &PrState,
    pr_number: PrNumber,
    new_sha: &CommitSha,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<Option<PendingReceipt>>, StateError> {
    match state.pending_dispatches.get(&pr_number) {
        Some(existing) if &existing.sha != new_sha => {
            let mut next = state.clone();
            let removed = next.pending_dispatches.remove(&pr_number);
            finalize_update(next, removed, CompactionMode::Standard, ctx)
        }
        _ => Ok(StateUpdate {
            next_state: None,
            outcome: None,
        }),
    }
}

/// Resets breakers (and optionally clears matching pending dispatches) for one
/// provider or all providers (`reset --repo <r> [--provider <p>] [--clear-pending]`).
///
/// When `options.clear_pending` is `true`, updates `cleared_before_attempt`
/// **only** for the cleared provider(s) and leaves all other providers' pending
/// receipts and watermarks untouched. When `false`, neither `pending_dispatches`
/// nor `cleared_before_attempt` is touched.
pub fn reset_providers(
    state: &PrState,
    options: &PrResetOptions,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<PrResetSummary>, StateError> {
    let now_sec = truncate_seconds(ctx.now);
    let mut next = state.clone();
    let mut summary = PrResetSummary::default();

    for (name, provider) in &mut next.providers {
        if options
            .provider
            .as_ref()
            .is_some_and(|target| target != name)
        {
            continue;
        }
        if clear_provider_breakers(provider) {
            summary.cleared_breakers.insert(name.clone());
        }
    }

    let mut protected_keys: BTreeSet<(PrNumber, CommitSha)> = BTreeSet::new();
    if options.clear_pending {
        let matching_prs: Vec<PrNumber> = next
            .pending_dispatches
            .iter()
            .filter_map(|(&pr, receipt)| {
                options
                    .provider
                    .as_ref()
                    .is_none_or(|target| target == &receipt.provider)
                    .then_some(pr)
            })
            .collect();

        for pr in matching_prs {
            if let Some(receipt) = next.pending_dispatches.remove(&pr) {
                // Ensure the ledger entry exists and stays protected during this
                // save's compaction so the newly established watermark is never
                // immediately pruned under tight `max_ledger_entries`.
                upsert_ledger_attempt(
                    &mut next,
                    receipt.pr_number,
                    &receipt.sha,
                    &receipt.provider,
                    receipt.attempt,
                    now_sec,
                );
                protected_keys.insert((receipt.pr_number, receipt.sha.clone()));
                let key = ledger_key(receipt.pr_number, &receipt.sha);
                let provider = next.providers.entry(receipt.provider.clone()).or_default();
                let entry = provider.cleared_before_attempt.entry(key).or_insert(0);
                if receipt.attempt > *entry {
                    *entry = receipt.attempt;
                }
                summary.cleared_pending.push(receipt);
            }
        }
    }

    if !summary.changed() {
        return Ok(StateUpdate {
            next_state: None,
            outcome: summary,
        });
    }

    finalize_update_preserving(
        next,
        summary,
        CompactionMode::Standard,
        &protected_keys,
        ctx,
    )
}

// --- Internal helpers ---

fn finalize_update<T>(
    next: PrState,
    outcome: T,
    mode: CompactionMode,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<T>, StateError> {
    if ctx.dry_run {
        return Ok(StateUpdate {
            next_state: None,
            outcome,
        });
    }
    let mut next = next;
    next.revision = next.revision.saturating_add(1);
    next.updated_at = truncate_seconds(ctx.now);
    compact_pr_state(
        &mut next,
        ctx.configured_providers,
        ctx.compaction,
        mode,
        ctx.now,
    )?;
    Ok(StateUpdate {
        next_state: Some(next),
        outcome,
    })
}

fn finalize_update_preserving<T>(
    mut next: PrState,
    outcome: T,
    mode: CompactionMode,
    protected_keys: &BTreeSet<(PrNumber, CommitSha)>,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<T>, StateError> {
    if ctx.dry_run {
        return Ok(StateUpdate {
            next_state: None,
            outcome,
        });
    }
    next.revision = next.revision.saturating_add(1);
    next.updated_at = truncate_seconds(ctx.now);
    compact_pr_state_preserving(
        &mut next,
        ctx.configured_providers,
        ctx.compaction,
        mode,
        ctx.now,
        protected_keys,
    )?;
    Ok(StateUpdate {
        next_state: Some(next),
        outcome,
    })
}

fn evict_pending(
    state: &PrState,
    pr_number: PrNumber,
    reason: EvictionReason,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<ReconcileTransition>, StateError> {
    let mut next = state.clone();
    let receipt = next
        .pending_dispatches
        .remove(&pr_number)
        .expect("checked present");
    finalize_update(
        next,
        ReconcileTransition {
            settlement: ReconcileSettlement::Evicted {
                pr_number: receipt.pr_number,
                sha: receipt.sha,
                provider: receipt.provider,
                reason: reason.as_str().to_owned(),
            },
            should_cascade: false,
            stale_receipt: false,
        },
        CompactionMode::Standard,
        ctx,
    )
}

fn handle_pending_timeout(
    state: &PrState,
    pr_number: PrNumber,
    elapsed_seconds: u64,
    defer_ceiling: u64,
    incomplete_reason: Option<&str>,
    ctx: &TransitionContext<'_>,
) -> Result<StateUpdate<ReconcileTransition>, StateError> {
    let existing = state
        .pending_dispatches
        .get(&pr_number)
        .expect("checked present");

    if let Some(reason) = incomplete_reason {
        if elapsed_seconds < defer_ceiling {
            return Ok(StateUpdate {
                next_state: None,
                outcome: ReconcileTransition {
                    settlement: ReconcileSettlement::DeferredPollIncomplete {
                        pr_number: existing.pr_number,
                        sha: existing.sha.clone(),
                        provider: existing.provider.clone(),
                        reason: classify_incomplete_evidence_reason(reason).to_owned(),
                    },
                    should_cascade: false,
                    stale_receipt: false,
                },
            });
        }
        // Row 21 past provider_timeout + hard_timeout_seconds -> Uncertain.
        let now_sec = truncate_seconds(ctx.now);
        let mut next = state.clone();
        let receipt = next
            .pending_dispatches
            .remove(&pr_number)
            .expect("checked present");
        record_ledger_terminal_state(
            &mut next,
            receipt.pr_number,
            &receipt.sha,
            &receipt.provider,
            receipt.attempt,
            LedgerTerminalState::Uncertain,
            now_sec,
        );
        return finalize_update(
            next,
            ReconcileTransition {
                settlement: ReconcileSettlement::Resolved {
                    pr_number: receipt.pr_number,
                    sha: receipt.sha,
                    provider: receipt.provider,
                    disposition: AttemptDisposition::Uncertain {
                        reason: "incomplete_evidence_hard_timeout".to_owned(),
                    },
                },
                should_cascade: false,
                stale_receipt: false,
            },
            CompactionMode::Standard,
            ctx,
        );
    }

    // Row 22: complete evidence past timeout -> TimedOut, provider-wide escalation, cascade.
    let now_sec = truncate_seconds(ctx.now);
    let mut next = state.clone();
    let receipt = next
        .pending_dispatches
        .remove(&pr_number)
        .expect("checked present");
    let provider = next.providers.entry(receipt.provider.clone()).or_default();
    provider.consecutive_timeouts = provider.consecutive_timeouts.saturating_add(1);
    let threshold = ctx.routing.timeout_breaker_threshold.max(1);
    let breaker_tripped = if provider.consecutive_timeouts >= threshold {
        let max_mins = i64::try_from(MAX_COOLDOWN_MINUTES).unwrap_or(1_440);
        let mins = i64::try_from(ctx.routing.timeout_cooldown_minutes)
            .unwrap_or(max_mins)
            .clamp(1, max_mins);
        if let Some(until) = now_sec.checked_add_signed(TimeDelta::minutes(mins)) {
            let until = truncate_seconds(until);
            if provider
                .cooldown_until
                .is_none_or(|cur| until >= truncate_seconds(cur))
            {
                provider.cooldown_until = Some(until);
                provider.cooldown_kind = Some(CooldownKind::Timeout);
                provider.cooldown_reason = Some("timeout_breaker".to_owned());
            }
            true
        } else {
            false
        }
    } else {
        false
    };

    finalize_update(
        next,
        ReconcileTransition {
            settlement: ReconcileSettlement::TimedOut {
                pr_number: receipt.pr_number,
                sha: receipt.sha,
                provider: receipt.provider,
                breaker_tripped,
            },
            should_cascade: true,
            stale_receipt: false,
        },
        CompactionMode::Standard,
        ctx,
    )
}

fn settle_disposition(
    state: &mut PrState,
    receipt: &mut PendingReceipt,
    disposition: &AttemptDisposition,
    policy: &ProviderPolicy,
    now_sec: DateTime<Utc>,
) -> bool {
    match disposition {
        AttemptDisposition::Succeeded {
            billable_credits, ..
        } => {
            let provider = state.providers.entry(receipt.provider.clone()).or_default();
            settle_monthly_credits(
                provider.monthly_window_start,
                &mut provider.monthly_count,
                receipt.charged_window_start,
                receipt.charged_credits,
                *billable_credits,
                &mut receipt.reservation_settled,
            );
            provider.consecutive_timeouts = 0;
            provider.last_succeeded_at = Some(now_sec);

            upsert_ledger_attempt(
                state,
                receipt.pr_number,
                &receipt.sha,
                &receipt.provider,
                receipt.attempt,
                now_sec,
            );
            if let Some(entry) = state.ledger_entry_mut(receipt.pr_number, &receipt.sha) {
                entry.completed_provider = Some(receipt.provider.clone());
                entry.terminal_state = None;
                entry.updated_at = now_sec;
            }
            false
        }
        AttemptDisposition::NoOp { .. } => {
            release_reservation(state, receipt);
            record_ledger_terminal_state(
                state,
                receipt.pr_number,
                &receipt.sha,
                &receipt.provider,
                receipt.attempt,
                LedgerTerminalState::NoOp,
                now_sec,
            );
            false
        }
        AttemptDisposition::Ineligible { .. } | AttemptDisposition::TransientFailure { .. } => {
            release_reservation(state, receipt);
            true
        }
        AttemptDisposition::ConfigError {
            reason,
            billing_inactive,
        } => {
            release_reservation(state, receipt);
            if *billing_inactive {
                apply_billing_cycle_breaker(
                    state,
                    &receipt.provider,
                    policy,
                    now_sec,
                    classify_billing_inactive_reason(reason),
                );
            }
            true
        }
        AttemptDisposition::QuotaDenied {
            retry_after,
            scope,
            reason,
        } => {
            release_reservation(state, receipt);
            let stored_reason = classify_quota_reason(*scope, reason);
            if let Some(until) = compute_rate_limit_until(
                now_sec,
                *scope,
                *retry_after,
                policy.limits.reset_day,
                policy.cooldown_minutes_fallback,
            ) && until > now_sec
            {
                let provider = state.providers.entry(receipt.provider.clone()).or_default();
                match (*scope, policy.breaker_scope) {
                    (LimitScope::BillingCycle, _) => {
                        if provider
                            .exhausted_until
                            .is_none_or(|cur| until >= truncate_seconds(cur))
                        {
                            provider.exhausted_until = Some(until);
                            provider.exhausted_reason = Some(stored_reason.to_owned());
                        }
                    }
                    (
                        LimitScope::RollingWindow | LimitScope::FairUse,
                        BreakerScope::ProviderAuthor,
                    ) => {
                        let author = normalize_author(&receipt.pr_author);
                        let should_update = provider
                            .author_cooldowns
                            .get(&author)
                            .is_none_or(|cur| until >= truncate_seconds(cur.cooldown_until));
                        if should_update {
                            provider.author_cooldowns.insert(
                                author,
                                AuthorCooldown {
                                    cooldown_until: until,
                                    reason: stored_reason.to_owned(),
                                },
                            );
                        }
                    }
                    (LimitScope::RollingWindow | LimitScope::FairUse, BreakerScope::Provider) => {
                        if provider
                            .cooldown_until
                            .is_none_or(|cur| until >= truncate_seconds(cur))
                        {
                            provider.cooldown_until = Some(until);
                            provider.cooldown_kind = Some(CooldownKind::RateLimit);
                            provider.cooldown_reason = Some(stored_reason.to_owned());
                        }
                    }
                }
            }
            true
        }
        AttemptDisposition::Uncertain { .. } => {
            // Retain reservation conservatively; no breaker, no cascade.
            receipt.reservation_settled = true;
            record_ledger_terminal_state(
                state,
                receipt.pr_number,
                &receipt.sha,
                &receipt.provider,
                receipt.attempt,
                LedgerTerminalState::Uncertain,
                now_sec,
            );
            false
        }
    }
}

fn release_reservation(state: &mut PrState, receipt: &mut PendingReceipt) -> bool {
    if receipt.reservation_settled {
        return false;
    }
    if let Some(provider) = state.providers.get_mut(&receipt.provider) {
        remove_one_timestamp(&mut provider.dispatch_timestamps, receipt.dispatched_at);
        refund_monthly_credits(
            provider.monthly_window_start,
            &mut provider.monthly_count,
            receipt.charged_window_start,
            receipt.charged_credits,
            &mut receipt.reservation_settled,
        );
    } else {
        receipt.reservation_settled = true;
    }
    true
}

fn apply_billing_cycle_breaker(
    state: &mut PrState,
    provider_name: &ProviderName,
    policy: &ProviderPolicy,
    now_sec: DateTime<Utc>,
    reason: &'static str,
) {
    let max_mins = i64::try_from(MAX_COOLDOWN_MINUTES).unwrap_or(1_440);
    let fallback_mins = i64::try_from(policy.cooldown_minutes_fallback)
        .unwrap_or(max_mins)
        .clamp(1, max_mins);
    let fallback_until = now_sec.checked_add_signed(TimeDelta::minutes(fallback_mins));
    let Some(until) = monthly_window_bounds(now_sec, policy.limits.reset_day)
        .map(|(_, end)| truncate_seconds(end))
        .or(fallback_until)
    else {
        return;
    };
    if until > now_sec {
        let provider = state.providers.entry(provider_name.clone()).or_default();
        if provider
            .exhausted_until
            .is_none_or(|cur| until >= truncate_seconds(cur))
        {
            provider.exhausted_until = Some(until);
            provider.exhausted_reason = Some(reason.to_owned());
        }
    }
}

fn realign_dispatch_timestamp(
    state: &mut PrState,
    provider_name: &ProviderName,
    old_ts: DateTime<Utc>,
    new_ts: DateTime<Utc>,
) {
    let old_sec = truncate_seconds(old_ts);
    let new_sec = truncate_seconds(new_ts);
    if old_sec == new_sec {
        return;
    }
    if let Some(provider) = state.providers.get_mut(provider_name)
        && remove_one_timestamp(&mut provider.dispatch_timestamps, old_sec)
    {
        provider.dispatch_timestamps.push(new_sec);
    }
}

const fn is_terminal_blocked(state: LedgerTerminalState, manual: bool) -> bool {
    match state {
        LedgerTerminalState::NoOp => true,
        LedgerTerminalState::Uncertain => !manual,
    }
}

fn record_ledger_terminal_state(
    state: &mut PrState,
    pr_number: PrNumber,
    sha: &CommitSha,
    provider: &ProviderName,
    attempt: u32,
    terminal_state: LedgerTerminalState,
    now_sec: DateTime<Utc>,
) {
    upsert_ledger_attempt(state, pr_number, sha, provider, attempt, now_sec);
    if let Some(entry) = state.ledger_entry_mut(pr_number, sha) {
        entry.completed_provider = None;
        entry.terminal_state = Some(terminal_state);
        entry.updated_at = now_sec;
    }
}

fn upsert_ledger_attempt(
    state: &mut PrState,
    pr_number: PrNumber,
    sha: &CommitSha,
    provider: &ProviderName,
    attempt: u32,
    now_sec: DateTime<Utc>,
) {
    match state.ledger_entry_mut(pr_number, sha) {
        Some(entry) => {
            entry.last_attempt = entry.last_attempt.max(attempt);
            if !entry.attempted_providers.iter().any(|p| p == provider) {
                entry.attempted_providers.push(provider.clone());
            }
            entry.terminal_state = None;
            entry.updated_at = now_sec;
        }
        None => {
            state.attempt_ledger.push(AttemptLedgerEntry {
                pr_number,
                sha: sha.clone(),
                last_attempt: attempt,
                attempted_providers: vec![provider.clone()],
                completed_provider: None,
                terminal_state: None,
                exhausted_notified: false,
                updated_at: now_sec,
            });
        }
    }
}

fn clear_provider_breakers(provider: &mut PrProviderState) -> bool {
    let had_any = provider.cooldown_until.is_some()
        || provider.cooldown_kind.is_some()
        || provider.cooldown_reason.is_some()
        || provider.exhausted_until.is_some()
        || provider.exhausted_reason.is_some()
        || !provider.author_cooldowns.is_empty()
        || provider.consecutive_timeouts > 0;
    provider.cooldown_until = None;
    provider.cooldown_kind = None;
    provider.cooldown_reason = None;
    provider.exhausted_until = None;
    provider.exhausted_reason = None;
    provider.author_cooldowns.clear();
    provider.consecutive_timeouts = 0;
    had_any
}

fn elapsed_secs(start: DateTime<Utc>, now_sec: DateTime<Utc>) -> u64 {
    let diff = now_sec
        .signed_duration_since(truncate_seconds(start))
        .num_seconds();
    u64::try_from(diff).unwrap_or(0)
}

fn invalid_state(message: &'static str) -> StateError {
    StateError::Serialize {
        path: None,
        line: None,
        column: None,
        message,
    }
}
