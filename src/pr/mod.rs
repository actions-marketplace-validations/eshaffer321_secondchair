//! Remote PR review routing contracts, state, compaction, pure transitions,
//! GitHub Actions variable storage, and shared probe helpers.
//!
//! Orchestration loops (`dispatch`, `reconcile`) and vendor adapters
//! (`coderabbit`, `greptile`) are added in Slices 1B.3–1B.4.

pub mod compact;
pub mod duration;
pub mod github_var;
pub mod probe_helpers;
pub mod state;
pub mod transitions;

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, Serializer};

use crate::env::EnvLookup;
use crate::github::{
    GhCheckRun, GhCommitStatus, GhIssueComment, GhPullReview, GitHubReadClient, GitHubWriteClient,
};
use crate::pr::state::{
    PendingReceipt, classify_billing_inactive_reason, classify_config_error_reason,
    classify_evidence_phrase, classify_in_progress_evidence, classify_ineligible_reason,
    classify_noop_reason, classify_quota_reason, classify_transient_reason,
    classify_uncertain_reason,
};
use crate::types::{
    CommitSha, CooldownKind, LimitScope, PrNumber, ProviderKind, ProviderName, RepoSlug,
    TriggerMode,
};

/// Context supplied to [`PrAdapter::trigger`] when dispatching one review attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrDispatchContext {
    pub repo: RepoSlug,
    pub repository_id: u64,
    pub pr_number: PrNumber,
    pub head_sha: CommitSha,
    pub pr_author: String,
    pub attempt: u32,
    pub attempt_id: String,
}

/// Declares which GitHub or vendor-API endpoints must be fetched before
/// calling [`PrAdapter::probe`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvidenceRequirements {
    pub issue_comments: bool,
    pub pull_reviews: bool,
    pub check_runs: bool,
    pub check_name_filter: Option<String>,
    pub commit_statuses: bool,
    pub remote_poll: bool,
}

/// Paginated endpoint response tracking whether fetching hit the page budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagedResult<T> {
    pub items: Vec<T>,
    pub truncated: bool,
}

/// Normalized vendor remote-poll payload (e.g., Greptile REST API v1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePollPayload {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billable_credits: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_commit_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributed_author_key: Option<String>,
}

/// Outcome of polling an API-triggered remote review.
///
/// [`fmt::Debug`] redacts raw `FailedTransient` messages so vendor error bodies
/// cannot leak into logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemotePollState {
    NotRequested,
    Ok(RemotePollPayload),
    NotFound,
    FailedTransient(String),
}

impl fmt::Debug for RemotePollState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRequested => f.write_str("NotRequested"),
            Self::Ok(payload) => f.debug_tuple("Ok").field(payload).finish(),
            Self::NotFound => f.write_str("NotFound"),
            Self::FailedTransient(reason) => f
                .debug_tuple("FailedTransient")
                .field(&classify_transient_reason(reason))
                .finish(),
        }
    }
}

/// Evidence snapshot passed to [`PrAdapter::probe`], with independent per-source
/// `truncated` flags so an unrelated truncated endpoint never invalidates an
/// authoritative poll.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrEvidence {
    pub repo: RepoSlug,
    pub pr_number: PrNumber,
    pub head_sha: CommitSha,
    pub captured_at: DateTime<Utc>,
    pub issue_comments: Option<PagedResult<GhIssueComment>>,
    pub reviews: Option<PagedResult<GhPullReview>>,
    pub check_runs: Option<PagedResult<GhCheckRun>>,
    pub commit_statuses: Option<PagedResult<GhCommitStatus>>,
    pub remote_poll: RemotePollState,
}

impl PrEvidence {
    /// Returns a static diagnostic reason if any source declared in `req` is
    /// truncated, missing, or transiently failed.
    ///
    /// Undeclared sources are ignored so, for example, a truncated comment
    /// thread does not make a `remote_poll`-only probe incomplete.
    #[must_use]
    pub fn incomplete_reason(&self, req: &EvidenceRequirements) -> Option<&'static str> {
        if req.issue_comments {
            match &self.issue_comments {
                None => return Some("issue_comments_missing"),
                Some(page) if page.truncated => return Some("issue_comments_truncated"),
                Some(_) => {}
            }
        }
        if req.pull_reviews {
            match &self.reviews {
                None => return Some("pull_reviews_missing"),
                Some(page) if page.truncated => return Some("pull_reviews_truncated"),
                Some(_) => {}
            }
        }
        if req.check_runs {
            match &self.check_runs {
                None => return Some("check_runs_missing"),
                Some(page) if page.truncated => return Some("check_runs_truncated"),
                Some(_) => {}
            }
        }
        if req.commit_statuses {
            match &self.commit_statuses {
                None => return Some("commit_statuses_missing"),
                Some(page) if page.truncated => return Some("commit_statuses_truncated"),
                Some(_) => {}
            }
        }
        if req.remote_poll {
            match &self.remote_poll {
                RemotePollState::NotRequested => return Some("remote_poll_missing"),
                RemotePollState::FailedTransient(_) => return Some("remote_poll_failed_transient"),
                RemotePollState::Ok(_) | RemotePollState::NotFound => {}
            }
        }
        None
    }

    /// Returns `true` when at least one required source in `req` is incomplete.
    #[must_use]
    pub fn has_incomplete_source(&self, req: &EvidenceRequirements) -> bool {
        self.incomplete_reason(req).is_some()
    }
}

/// Complete, non-conflated terminal outcome for one PR review attempt.
///
/// Both [`fmt::Debug`] and [`Serialize`] emit only allowlisted static or
/// vendor-enum `reason` / `evidence` phrases (see [`Self::sanitized`]) so raw
/// vendor HTTP bodies, tokens, or comment text cannot leak into logs or `--json`
/// reports.
#[derive(Clone, PartialEq, Eq)]
pub enum AttemptDisposition {
    /// Review finished (settle against `billable_credits` when reported by vendor).
    Succeeded {
        evidence: String,
        billable_credits: Option<u32>,
    },
    /// Terminal no-op for this SHA (e.g., `NO_REVIEWABLE_FILES`, `NO_REVIEW_NEEDED`).
    /// No cascade, refund.
    NoOp { reason: String },
    /// Provider cannot review this PR (e.g., `AUTHOR_NOT_COVERED`).
    /// Cascade, no breaker, refund.
    Ineligible { reason: String },
    /// Definite provider-side transient error (`BILLING_CHECK_UNAVAILABLE`,
    /// internal `FAILED`, vendor `CANCELLED`). Cascade, no breaker, refund.
    TransientFailure { reason: String },
    /// Config/subscription error (`MissingSecretEnv`, `AuthRejected`,
    /// `SUBSCRIPTION_INACTIVE`/`UNPAID`, disabled tier). Cascade, optional
    /// `BillingCycle` breaker if `billing_inactive`, refund.
    ConfigError {
        reason: String,
        billing_inactive: bool,
    },
    /// Explicit quota or rate-limit denial. Trip breaker, cascade, refund.
    QuotaDenied {
        retry_after: Option<Duration>,
        scope: LimitScope,
        reason: String,
    },
    /// Outcome could not be determined (`Unconfirmed`/`Submitting` timed out,
    /// unknown `skipReason`, hard timeout with incomplete poll).
    /// NO cascade, NO breaker, retain charge conservatively.
    Uncertain { reason: String },
}

#[derive(Debug, Serialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
enum AttemptDispositionWire {
    Succeeded {
        evidence: &'static str,
        billable_credits: Option<u32>,
    },
    NoOp {
        reason: &'static str,
    },
    Ineligible {
        reason: &'static str,
    },
    TransientFailure {
        reason: &'static str,
    },
    ConfigError {
        reason: &'static str,
        billing_inactive: bool,
    },
    QuotaDenied {
        retry_after: Option<Duration>,
        scope: LimitScope,
        reason: &'static str,
    },
    Uncertain {
        reason: &'static str,
    },
}

impl AttemptDisposition {
    fn to_wire(&self) -> AttemptDispositionWire {
        match self {
            Self::Succeeded {
                evidence,
                billable_credits,
            } => AttemptDispositionWire::Succeeded {
                evidence: classify_evidence_phrase(evidence),
                billable_credits: *billable_credits,
            },
            Self::NoOp { reason } => AttemptDispositionWire::NoOp {
                reason: classify_noop_reason(reason),
            },
            Self::Ineligible { reason } => AttemptDispositionWire::Ineligible {
                reason: classify_ineligible_reason(reason),
            },
            Self::TransientFailure { reason } => AttemptDispositionWire::TransientFailure {
                reason: classify_transient_reason(reason),
            },
            Self::ConfigError {
                reason,
                billing_inactive,
            } => AttemptDispositionWire::ConfigError {
                reason: if *billing_inactive {
                    classify_billing_inactive_reason(reason)
                } else {
                    classify_config_error_reason(reason)
                },
                billing_inactive: *billing_inactive,
            },
            Self::QuotaDenied {
                retry_after,
                scope,
                reason,
            } => AttemptDispositionWire::QuotaDenied {
                retry_after: *retry_after,
                scope: *scope,
                reason: classify_quota_reason(*scope, reason),
            },
            Self::Uncertain { reason } => AttemptDispositionWire::Uncertain {
                reason: classify_uncertain_reason(reason),
            },
        }
    }

    /// Returns a copy whose `reason` / `evidence` string is normalized strictly
    /// into an allowlisted static or vendor-enum phrase.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        match self.to_wire() {
            AttemptDispositionWire::Succeeded {
                evidence,
                billable_credits,
            } => Self::Succeeded {
                evidence: evidence.to_owned(),
                billable_credits,
            },
            AttemptDispositionWire::NoOp { reason } => Self::NoOp {
                reason: reason.to_owned(),
            },
            AttemptDispositionWire::Ineligible { reason } => Self::Ineligible {
                reason: reason.to_owned(),
            },
            AttemptDispositionWire::TransientFailure { reason } => Self::TransientFailure {
                reason: reason.to_owned(),
            },
            AttemptDispositionWire::ConfigError {
                reason,
                billing_inactive,
            } => Self::ConfigError {
                reason: reason.to_owned(),
                billing_inactive,
            },
            AttemptDispositionWire::QuotaDenied {
                retry_after,
                scope,
                reason,
            } => Self::QuotaDenied {
                retry_after,
                scope,
                reason: reason.to_owned(),
            },
            AttemptDispositionWire::Uncertain { reason } => Self::Uncertain {
                reason: reason.to_owned(),
            },
        }
    }
}

impl fmt::Debug for AttemptDisposition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.to_wire().fmt(f)
    }
}

impl Serialize for AttemptDisposition {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_wire().serialize(serializer)
    }
}

/// Synchronous verdict emitted by [`PrAdapter::probe`].
///
/// [`fmt::Debug`] emits only classified `InProgress.evidence` phrases.
#[derive(Clone, PartialEq, Eq)]
pub enum ProbeVerdict {
    Waiting,
    InProgress { evidence: String },
    Resolved(AttemptDisposition),
}

impl fmt::Debug for ProbeVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Waiting => f.write_str("Waiting"),
            Self::InProgress { evidence } => f
                .debug_struct("InProgress")
                .field("evidence", &classify_in_progress_evidence(evidence))
                .finish(),
            Self::Resolved(disposition) => f.debug_tuple("Resolved").field(disposition).finish(),
        }
    }
}

/// Result returned by [`PrAdapter::trigger`].
///
/// [`fmt::Debug`] emits only classified `Ambiguous.reason` phrases.
#[derive(Clone, PartialEq, Eq)]
pub enum TriggerResult {
    Accepted {
        trigger_comment_id: Option<u64>,
        dispatched_at_override: Option<DateTime<Utc>>,
        remote_review_id: Option<String>,
    },
    /// POST may have been accepted (`5xx` or post-connect timeout).
    Ambiguous { reason: String },
    /// Definitely NOT accepted (pre-send DNS/connect/TLS, or explicit `4xx` rejection/quota).
    Rejected(AttemptDisposition),
}

impl fmt::Debug for TriggerResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accepted {
                trigger_comment_id,
                dispatched_at_override,
                remote_review_id,
            } => f
                .debug_struct("Accepted")
                .field("trigger_comment_id", trigger_comment_id)
                .field("dispatched_at_override", dispatched_at_override)
                .field("remote_review_id", remote_review_id)
                .finish(),
            Self::Ambiguous { reason } => f
                .debug_struct("Ambiguous")
                .field("reason", &classify_transient_reason(reason))
                .finish(),
            Self::Rejected(disposition) => f.debug_tuple("Rejected").field(disposition).finish(),
        }
    }
}

/// Separate read/write GitHub clients because fine-grained PATs cannot call
/// the Checks API (`01 §3.3`, `04 §5.1`).
///
/// [`fmt::Debug`] redacts all client and environment fields so tokens and
/// environment variable values are never formatted.
pub struct PrRuntime {
    pub github_read: Arc<dyn GitHubReadClient>,
    pub github_write: Arc<dyn GitHubWriteClient>,
    pub http: reqwest::Client,
    pub env: Arc<dyn EnvLookup>,
}

impl fmt::Debug for PrRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrRuntime")
            .field("github_read", &"[REDACTED]")
            .field("github_write", &"[REDACTED]")
            .field("http", &"[REDACTED]")
            .field("env", &"[REDACTED]")
            .finish()
    }
}

/// Internal adapter contract for triggering and probing a remote PR reviewer.
#[async_trait]
pub trait PrAdapter: Send + Sync {
    fn name(&self) -> &ProviderName;
    fn kind(&self) -> ProviderKind;
    fn trigger_mode(&self) -> TriggerMode;
    fn evidence_requirements(&self, receipt: &PendingReceipt) -> EvidenceRequirements;

    async fn trigger(&self, ctx: &PrDispatchContext, rt: &PrRuntime) -> TriggerResult;

    async fn poll_remote(&self, remote_review_id: &str, rt: &PrRuntime) -> RemotePollState {
        let _ = (remote_review_id, rt);
        RemotePollState::NotRequested
    }

    /// Pure, synchronous verdict against only the declared evidence.
    fn probe(&self, receipt: &PendingReceipt, evidence: &PrEvidence) -> ProbeVerdict;
}

/// Reason a candidate PR provider was skipped during dispatch selection or cascade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrSkipReason {
    Disabled,
    AlreadyAttempted,
    Cooldown {
        cooldown_kind: CooldownKind,
        until: DateTime<Utc>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    AuthorCooldown {
        until: DateTime<Utc>,
        reason: String,
    },
    BillingCycleExhausted {
        until: DateTime<Utc>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    HourlyCapExceeded {
        count: usize,
        cap: NonZeroU32,
        #[serde(skip_serializing_if = "Option::is_none")]
        ready_at: Option<DateTime<Utc>>,
    },
    Rolling7dCapExceeded {
        count: usize,
        cap: NonZeroU32,
        #[serde(skip_serializing_if = "Option::is_none")]
        ready_at: Option<DateTime<Utc>>,
    },
    MonthlyCapExceeded {
        used: u32,
        cap: NonZeroU32,
        #[serde(skip_serializing_if = "Option::is_none")]
        ready_at: Option<DateTime<Utc>>,
    },
    Rejected {
        disposition: AttemptDisposition,
    },
}

/// Record of a PR provider skipped during dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedProvider {
    pub provider: ProviderName,
    pub reason: PrSkipReason,
}

/// Structured outcome of a PR `dispatch` invocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DispatchReport {
    Skipped {
        pr_number: PrNumber,
        reason: String,
    },
    AlreadyPending {
        receipt: PendingReceipt,
    },
    AlreadyCompleted {
        pr_number: PrNumber,
        sha: CommitSha,
        provider: ProviderName,
    },
    Dispatched {
        receipt: PendingReceipt,
        superseded: Option<PendingReceipt>,
        skipped: Vec<SkippedProvider>,
    },
    Unconfirmed {
        receipt: PendingReceipt,
        reason: String,
        skipped: Vec<SkippedProvider>,
    },
    AllExhausted {
        pr_number: PrNumber,
        sha: CommitSha,
        notified: bool,
        skipped: Vec<SkippedProvider>,
    },
    DryRunSelected {
        provider: ProviderName,
        attempt: u32,
        would_supersede: bool,
        skipped: Vec<SkippedProvider>,
    },
    DryRunAllExhausted {
        skipped: Vec<SkippedProvider>,
    },
}

/// Settlement produced when reconciling a single pull request's pending receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "settlement", rename_all = "snake_case")]
pub enum ReconcileSettlement {
    NoPending,
    Waiting {
        pr_number: PrNumber,
        sha: CommitSha,
        provider: ProviderName,
        elapsed_seconds: u64,
    },
    InProgress {
        pr_number: PrNumber,
        sha: CommitSha,
        provider: ProviderName,
        evidence: String,
    },
    DeferredPollIncomplete {
        pr_number: PrNumber,
        sha: CommitSha,
        provider: ProviderName,
        reason: String,
    },
    Adopted {
        receipt: PendingReceipt,
    },
    Evicted {
        pr_number: PrNumber,
        sha: CommitSha,
        provider: ProviderName,
        reason: String,
    },
    Resolved {
        pr_number: PrNumber,
        sha: CommitSha,
        provider: ProviderName,
        disposition: AttemptDisposition,
    },
    TimedOut {
        pr_number: PrNumber,
        sha: CommitSha,
        provider: ProviderName,
        breaker_tripped: bool,
    },
}

/// Composes settlement + optional cascade so ambiguous cascades
/// (`TimedOut` -> `Unconfirmed`) are exact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReconcileOutcome {
    pub settlement: ReconcileSettlement,
    pub cascade: Option<DispatchReport>,
}

/// Per-PR error collected while executing a batched reconcile (`--all-pending`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReconcileItemError {
    pub pr_number: PrNumber,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderName>,
    pub message: String,
}

/// Aggregated report for reconciling multiple pending pull requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReconcileBatchReport {
    pub results: Vec<ReconcileOutcome>,
    pub errors: Vec<ReconcileItemError>,
}
