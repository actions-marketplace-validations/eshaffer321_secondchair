//! Property-based state-machine invariant tests (`docs/design/06-roadmap-and-verification.md` §5):
//! 1. No double refund (across dispatch, reconcile, retry, reset, replay, and rollover).
//! 2. No auto-cascade during uncertainty (`Submitting`, `Unconfirmed`, `Uncertain`, `NoOp`,
//!    `Succeeded`) — including subsequent automatic dispatch attempts after `Uncertain` / `NoOp`.
//! 3. Cross-PR isolation (including tight `max_bytes` compaction, provider-scoped resets,
//!    preservation of existing non-zero watermarks, and actual `adopt_orphaned_marker` calls).
//! 4. Strict `dry_run` invariance and compaction idempotency/determinism (including orphan
//!    providers whose last `> 1h` timestamp is trimmed in step 2).

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, Datelike as _, TimeDelta, TimeZone, Utc};
use proptest::prelude::*;
use secondchair::error::StateError;
use secondchair::pr::compact::{CompactionConfig, CompactionMode, compact_pr_state};
use secondchair::pr::state::{
    AttemptLedgerEntry, LedgerTerminalState, PendingReceipt, PrProviderState, PrState,
    ReceiptTarget, format_attempt_id, ledger_key,
};
use secondchair::pr::transitions::{
    AdoptMarkerOutcome, BeginSubmitOutcome, DispatchPlan, DispatchRequest, EvictionReason,
    OrphanedMarker, PrResetOptions, ProviderPolicy, ReconcileEvent, RoutingPolicy, SubmitRequest,
    TransitionContext, TriggerTransition, adopt_orphaned_marker, apply_trigger_result,
    begin_submit, reconcile_pending, reset_providers, select_dispatch_candidate,
};
use secondchair::pr::{AttemptDisposition, ProbeVerdict, ReconcileSettlement, TriggerResult};
use secondchair::quota::QuotaLimits;
use secondchair::types::{
    AttemptStatus, BreakerScope, CommitSha, LimitScope, PrNumber, ProviderKind, ProviderName,
    ResetDay, TriggerMode,
};

const REPO_ID: u64 = 42;

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
}

fn pr(n: u64) -> PrNumber {
    PrNumber::try_from(n).unwrap()
}

fn sha(n: u8) -> CommitSha {
    CommitSha::try_from(format!("{n:02x}{:038}", 0)).unwrap()
}

fn pname(name: &str) -> ProviderName {
    ProviderName::try_from(name).unwrap()
}

fn nz(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn policy_for(idx: u8, monthly_cap: Option<u32>, credits: u32) -> ProviderPolicy {
    match idx % 2 {
        0 => ProviderPolicy {
            name: pname("coderabbit"),
            kind: ProviderKind::CodeRabbit,
            trigger_mode: TriggerMode::Comment,
            enabled: true,
            breaker_scope: BreakerScope::ProviderAuthor,
            cooldown_minutes_fallback: 15,
            timeout_seconds: Some(300),
            limits: QuotaLimits {
                monthly_cap: monthly_cap.map(nz),
                reset_day: ResetDay::new(1).unwrap(),
                credits_per_dispatch: nz(credits),
                ..QuotaLimits::default()
            },
        },
        _ => ProviderPolicy {
            name: pname("greptile"),
            kind: ProviderKind::Greptile,
            trigger_mode: TriggerMode::Api,
            enabled: true,
            breaker_scope: BreakerScope::Provider,
            cooldown_minutes_fallback: 15,
            timeout_seconds: Some(300),
            limits: QuotaLimits {
                monthly_cap: monthly_cap.map(nz),
                reset_day: ResetDay::new(1).unwrap(),
                credits_per_dispatch: nz(credits),
                ..QuotaLimits::default()
            },
        },
    }
}

#[derive(Debug, Clone)]
enum DispKind {
    Succeeded(Option<u32>),
    NoOp,
    Ineligible,
    TransientFailure,
    ConfigError(bool),
    QuotaDenied(LimitScope),
    Uncertain,
}

impl DispKind {
    fn into_disposition(self) -> AttemptDisposition {
        match self {
            Self::Succeeded(billable_credits) => AttemptDisposition::Succeeded {
                evidence: "completed".to_owned(),
                billable_credits,
            },
            Self::NoOp => AttemptDisposition::NoOp {
                reason: "NO_REVIEWABLE_FILES".to_owned(),
            },
            Self::Ineligible => AttemptDisposition::Ineligible {
                reason: "AUTHOR_NOT_COVERED".to_owned(),
            },
            Self::TransientFailure => AttemptDisposition::TransientFailure {
                reason: "transient_failure".to_owned(),
            },
            Self::ConfigError(billing_inactive) => AttemptDisposition::ConfigError {
                reason: if billing_inactive {
                    "SUBSCRIPTION_INACTIVE"
                } else {
                    "config_error"
                }
                .to_owned(),
                billing_inactive,
            },
            Self::QuotaDenied(scope) => AttemptDisposition::QuotaDenied {
                retry_after: Some(Duration::from_secs(180)),
                scope,
                reason: "rate_limited".to_owned(),
            },
            Self::Uncertain => AttemptDisposition::Uncertain {
                reason: "unknown_skip_reason".to_owned(),
            },
        }
    }
}

#[derive(Debug, Clone)]
enum Op {
    AdvanceSecs(u64),
    AdvanceToNextMonth,
    Submit {
        pr_num: u64,
        sha_id: u8,
        provider_idx: u8,
        author_idx: u8,
        manual: bool,
        commit_save: bool,
    },
    TriggerAccepted {
        pr_num: u64,
        override_offset_secs: i64,
        commit_save: bool,
    },
    TriggerAmbiguous {
        pr_num: u64,
        commit_save: bool,
    },
    TriggerRejected {
        pr_num: u64,
        disp: DispKind,
        commit_save: bool,
    },
    ReplayStaleTrigger {
        seen_idx: usize,
        disp: DispKind,
    },
    ReplayStaleReconcile {
        seen_idx: usize,
        disp: DispKind,
    },
    ReconcileWaiting {
        pr_num: u64,
        incomplete: bool,
        commit_save: bool,
    },
    ReconcileInProgress {
        pr_num: u64,
        commit_save: bool,
    },
    ReconcileMarker {
        pr_num: u64,
        commit_save: bool,
    },
    ReconcileResolved {
        pr_num: u64,
        disp: DispKind,
        commit_save: bool,
    },
    ReconcileEvict {
        pr_num: u64,
        commit_save: bool,
    },
    Reset {
        provider_idx: Option<u8>,
        clear_pending: bool,
    },
    AdoptOrphan {
        pr_num: u64,
        sha_id: u8,
        provider_idx: u8,
        attempt: u32,
    },
}

fn arb_scope() -> impl Strategy<Value = LimitScope> {
    prop_oneof![
        Just(LimitScope::RollingWindow),
        Just(LimitScope::FairUse),
        Just(LimitScope::BillingCycle),
    ]
}

fn arb_disp() -> impl Strategy<Value = DispKind> {
    prop_oneof![
        prop::option::of(0u32..=5).prop_map(DispKind::Succeeded),
        Just(DispKind::NoOp),
        Just(DispKind::Ineligible),
        Just(DispKind::TransientFailure),
        any::<bool>().prop_map(DispKind::ConfigError),
        arb_scope().prop_map(DispKind::QuotaDenied),
        Just(DispKind::Uncertain),
    ]
}

fn arb_op(max_pr: u64) -> impl Strategy<Value = Op> {
    prop_oneof![
        (1u64..=1_800).prop_map(Op::AdvanceSecs),
        Just(Op::AdvanceToNextMonth),
        (
            1u64..=max_pr,
            1u8..=4,
            0u8..=1,
            0u8..=2,
            any::<bool>(),
            any::<bool>()
        )
            .prop_map(
                |(pr_num, sha_id, provider_idx, author_idx, manual, commit_save)| Op::Submit {
                    pr_num,
                    sha_id,
                    provider_idx,
                    author_idx,
                    manual,
                    commit_save,
                }
            ),
        (1u64..=max_pr, -2i64..=5, any::<bool>()).prop_map(
            |(pr_num, override_offset_secs, commit_save)| Op::TriggerAccepted {
                pr_num,
                override_offset_secs,
                commit_save,
            }
        ),
        (1u64..=max_pr, any::<bool>()).prop_map(|(pr_num, commit_save)| Op::TriggerAmbiguous {
            pr_num,
            commit_save,
        }),
        (1u64..=max_pr, arb_disp(), any::<bool>()).prop_map(|(pr_num, disp, commit_save)| {
            Op::TriggerRejected {
                pr_num,
                disp,
                commit_save,
            }
        }),
        (0usize..=64, arb_disp())
            .prop_map(|(seen_idx, disp)| Op::ReplayStaleTrigger { seen_idx, disp }),
        (0usize..=64, arb_disp())
            .prop_map(|(seen_idx, disp)| Op::ReplayStaleReconcile { seen_idx, disp }),
        (1u64..=max_pr, any::<bool>(), any::<bool>()).prop_map(
            |(pr_num, incomplete, commit_save)| Op::ReconcileWaiting {
                pr_num,
                incomplete,
                commit_save,
            }
        ),
        (1u64..=max_pr, any::<bool>()).prop_map(|(pr_num, commit_save)| {
            Op::ReconcileInProgress {
                pr_num,
                commit_save,
            }
        }),
        (1u64..=max_pr, any::<bool>()).prop_map(|(pr_num, commit_save)| Op::ReconcileMarker {
            pr_num,
            commit_save,
        }),
        (1u64..=max_pr, arb_disp(), any::<bool>()).prop_map(|(pr_num, disp, commit_save)| {
            Op::ReconcileResolved {
                pr_num,
                disp,
                commit_save,
            }
        }),
        (1u64..=max_pr, any::<bool>()).prop_map(|(pr_num, commit_save)| Op::ReconcileEvict {
            pr_num,
            commit_save,
        }),
        (prop::option::of(0u8..=1), any::<bool>()).prop_map(|(provider_idx, clear_pending)| {
            Op::Reset {
                provider_idx,
                clear_pending,
            }
        }),
        (1u64..=max_pr, 1u8..=4, 0u8..=1, 1u32..=5).prop_map(
            |(pr_num, sha_id, provider_idx, attempt)| Op::AdoptOrphan {
                pr_num,
                sha_id,
                provider_idx,
                attempt,
            }
        ),
    ]
}

fn author_for(idx: u8) -> &'static str {
    match idx % 3 {
        0 => "Alice",
        1 => "bob",
        _ => "carol",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LedgerDebitState {
    Active,
    Kept,
    Refunded,
    SettledActual(u32),
}

#[derive(Debug, Clone)]
struct TrackedDebit {
    provider: ProviderName,
    window_start: DateTime<Utc>,
    charged: u32,
    state: LedgerDebitState,
}

fn expected_window_count(
    debits: &[TrackedDebit],
    provider: &ProviderName,
    window_start: DateTime<Utc>,
) -> u32 {
    debits
        .iter()
        .filter(|d| &d.provider == provider && d.window_start == window_start)
        .fold(0u32, |acc, d| match d.state {
            LedgerDebitState::Active | LedgerDebitState::Kept => acc.saturating_add(d.charged),
            LedgerDebitState::Refunded => acc,
            LedgerDebitState::SettledActual(actual) => acc.saturating_add(actual),
        })
}

fn next_month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    let d = now.date_naive();
    let (y, m) = if d.month() == 12 {
        (d.year() + 1, 1)
    } else {
        (d.year(), d.month() + 1)
    };
    utc(y, m, 1, 0, 0, 1)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Invariant 1 (06 §5): No confirmed or uncertain reservation is ever refunded
    /// more than once across any arbitrary sequence of dispatch, reconcile, retry,
    /// reset, stale trigger/reconcile replay, crash, and monthly rollover events.
    #[test]
    fn prop_no_double_refund_across_arbitrary_sequences(
        ops in prop::collection::vec(arb_op(4), 1..=60)
    ) {
        let mut now = utc(2026, 12, 17, 12, 0, 0);
        let p0 = policy_for(0, Some(10_000), 2);
        let p1 = policy_for(1, Some(10_000), 3);
        let policies = [p0, p1];
        let cfg: BTreeMap<_, _> = policies.iter().map(|p| (p.name.clone(), p.limits)).collect();
        let routing = RoutingPolicy::default();
        let comp = CompactionConfig::default();

        let mut state = PrState::empty_for_repo(REPO_ID, now);
        let mut debits: Vec<TrackedDebit> = Vec::new();
        let mut active_debit_by_pr: BTreeMap<PrNumber, usize> = BTreeMap::new();
        let mut seen_receipts: Vec<PendingReceipt> = Vec::new();
        let mut comment_seq = 1u64;

        let policy_by_name = |name: &ProviderName| -> &ProviderPolicy {
            policies.iter().find(|p| &p.name == name).unwrap()
        };

        for op in ops {
            let c = TransitionContext {
                configured_providers: &cfg,
                routing: &routing,
                compaction: &comp,
                now,
                dry_run: false,
            };

            match op {
                Op::AdvanceSecs(secs) => {
                    now += TimeDelta::seconds(secs as i64);
                }
                Op::AdvanceToNextMonth => {
                    now = next_month_start(now);
                }
                Op::Submit { pr_num, sha_id, provider_idx, author_idx, manual, commit_save } => {
                    let pol = &policies[(provider_idx % 2) as usize];
                    let upd = begin_submit(
                        &state,
                        &SubmitRequest {
                            repository_id: REPO_ID,
                            pr_number: pr(pr_num),
                            sha: sha(sha_id),
                            pr_author: author_for(author_idx).to_owned(),
                            baselines: Default::default(),
                            manual,
                        },
                        pol,
                        &c,
                    ).unwrap();
                    if commit_save && let Some(next) = upd.next_state {
                        if let BeginSubmitOutcome::Submitting { receipt, superseded } = upd.outcome {
                            if superseded.is_some()
                                && let Some(old_id) = active_debit_by_pr.remove(&pr(pr_num))
                            {
                                debits[old_id].state = LedgerDebitState::Kept;
                            }
                            if let Some(ws) = receipt.charged_window_start {
                                let id = debits.len();
                                debits.push(TrackedDebit {
                                    provider: receipt.provider.clone(),
                                    window_start: ws,
                                    charged: receipt.charged_credits,
                                    state: LedgerDebitState::Active,
                                });
                                active_debit_by_pr.insert(pr(pr_num), id);
                            }
                            seen_receipts.push(receipt);
                        }
                        state = next;
                    }
                }
                Op::TriggerAccepted { pr_num, override_offset_secs, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policy_by_name(&cur.provider);
                        comment_seq += 1;
                        let upd = apply_trigger_result(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &TriggerResult::Accepted {
                                trigger_comment_id: Some(comment_seq),
                                dispatched_at_override: Some(now + TimeDelta::seconds(override_offset_secs)),
                                remote_review_id: Some(format!("rev-{comment_seq}")),
                            },
                            pol,
                            &c,
                        ).unwrap();
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::TriggerAmbiguous { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policy_by_name(&cur.provider);
                        let upd = apply_trigger_result(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &TriggerResult::Ambiguous { reason: "transient_failure".to_owned() },
                            pol,
                            &c,
                        ).unwrap();
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::TriggerRejected { pr_num, disp, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policy_by_name(&cur.provider);
                        let disposition = disp.clone().into_disposition();
                        let upd = apply_trigger_result(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &TriggerResult::Rejected(disposition),
                            pol,
                            &c,
                        ).unwrap();
                        if commit_save && let Some(next) = upd.next_state {
                            if matches!(upd.outcome, TriggerTransition::Rejected { .. })
                                && let Some(id) = active_debit_by_pr.remove(&pr(pr_num))
                            {
                                let d = &mut debits[id];
                                prop_assert_eq!(d.state, LedgerDebitState::Active);
                                let prev_ws = state.providers[&cur.provider].monthly_window_start;
                                d.state = match disp {
                                    DispKind::Uncertain | DispKind::Succeeded(None) => LedgerDebitState::Kept,
                                    DispKind::Succeeded(Some(actual)) => {
                                        if prev_ws == Some(d.window_start) {
                                            LedgerDebitState::SettledActual(actual)
                                        } else {
                                            LedgerDebitState::Kept
                                        }
                                    }
                                    _ => {
                                        if prev_ws == Some(d.window_start) {
                                            LedgerDebitState::Refunded
                                        } else {
                                            LedgerDebitState::Kept
                                        }
                                    }
                                };
                            }
                            state = next;
                        }
                    }
                }
                Op::ReplayStaleTrigger { seen_idx, disp } => {
                    if !seen_receipts.is_empty() {
                        let old = &seen_receipts[seen_idx % seen_receipts.len()];
                        let is_live_submitting = state
                            .pending_dispatches
                            .get(&old.pr_number)
                            .is_some_and(|r| r.target() == old.target() && r.status == AttemptStatus::Submitting);
                        if !is_live_submitting {
                            let pol = policy_by_name(&old.provider);
                            let upd = apply_trigger_result(
                                &state,
                                old.pr_number,
                                old.target(),
                                &TriggerResult::Rejected(disp.into_disposition()),
                                pol,
                                &c,
                            ).unwrap();
                            prop_assert_eq!(upd.next_state, None);
                            prop_assert_eq!(upd.outcome, TriggerTransition::NoOpStaleReceipt);
                        }
                    }
                }
                Op::ReplayStaleReconcile { seen_idx, disp } => {
                    if !seen_receipts.is_empty() {
                        let old = &seen_receipts[seen_idx % seen_receipts.len()];
                        let is_live_same = state
                            .pending_dispatches
                            .get(&old.pr_number)
                            .is_some_and(|r| r.target() == old.target());
                        if !is_live_same {
                            let had_other = state.pending_dispatches.contains_key(&old.pr_number);
                            let pol = policy_by_name(&old.provider);
                            let upd = reconcile_pending(
                                &state,
                                old.pr_number,
                                old.target(),
                                &ReconcileEvent::Probed {
                                    verdict: ProbeVerdict::Resolved(disp.into_disposition()),
                                    incomplete_evidence_reason: None,
                                },
                                Some(pol),
                                &c,
                            ).unwrap();
                            prop_assert_eq!(upd.next_state, None);
                            prop_assert_eq!(upd.outcome.settlement, ReconcileSettlement::NoPending);
                            prop_assert_eq!(upd.outcome.stale_receipt, had_other);
                        }
                    }
                }
                Op::ReconcileWaiting { pr_num, incomplete, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policy_by_name(&cur.provider);
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::Probed {
                                verdict: ProbeVerdict::Waiting,
                                incomplete_evidence_reason: incomplete.then(|| "issue_comments_truncated".to_owned()),
                            },
                            Some(pol),
                            &c,
                        ).unwrap();
                        if commit_save && let Some(next) = upd.next_state {
                            if !next.pending_dispatches.contains_key(&pr(pr_num))
                                && let Some(id) = active_debit_by_pr.remove(&pr(pr_num))
                            {
                                debits[id].state = LedgerDebitState::Kept;
                            }
                            state = next;
                        }
                    }
                }
                Op::ReconcileInProgress { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policy_by_name(&cur.provider);
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::Probed {
                                verdict: ProbeVerdict::InProgress { evidence: "in_progress".to_owned() },
                                incomplete_evidence_reason: None,
                            },
                            Some(pol),
                            &c,
                        ).unwrap();
                        if commit_save && let Some(next) = upd.next_state {
                            if !next.pending_dispatches.contains_key(&pr(pr_num))
                                && let Some(id) = active_debit_by_pr.remove(&pr(pr_num))
                            {
                                debits[id].state = LedgerDebitState::Kept;
                            }
                            state = next;
                        }
                    }
                }
                Op::ReconcileMarker { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policy_by_name(&cur.provider);
                        comment_seq += 1;
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::TrustedMarkerFound {
                                comment_id: comment_seq,
                                created_at: now,
                            },
                            Some(pol),
                            &c,
                        ).unwrap();
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReconcileResolved { pr_num, disp, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policy_by_name(&cur.provider);
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::Probed {
                                verdict: ProbeVerdict::Resolved(disp.clone().into_disposition()),
                                incomplete_evidence_reason: None,
                            },
                            Some(pol),
                            &c,
                        ).unwrap();
                        if commit_save && let Some(next) = upd.next_state {
                            if let Some(id) = active_debit_by_pr.remove(&pr(pr_num)) {
                                let d = &mut debits[id];
                                prop_assert_eq!(d.state, LedgerDebitState::Active);
                                let prev_ws = state.providers[&cur.provider].monthly_window_start;
                                d.state = match disp {
                                    DispKind::Uncertain | DispKind::Succeeded(None) => LedgerDebitState::Kept,
                                    DispKind::Succeeded(Some(actual)) => {
                                        if prev_ws == Some(d.window_start) {
                                            LedgerDebitState::SettledActual(actual)
                                        } else {
                                            LedgerDebitState::Kept
                                        }
                                    }
                                    _ => {
                                        if prev_ws == Some(d.window_start) {
                                            LedgerDebitState::Refunded
                                        } else {
                                            LedgerDebitState::Kept
                                        }
                                    }
                                };
                            }
                            state = next;
                        }
                    }
                }
                Op::ReconcileEvict { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policy_by_name(&cur.provider);
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::Evict { reason: EvictionReason::HeadShaChanged },
                            Some(pol),
                            &c,
                        ).unwrap();
                        if commit_save && let Some(next) = upd.next_state {
                            if let Some(id) = active_debit_by_pr.remove(&pr(pr_num)) {
                                debits[id].state = LedgerDebitState::Kept;
                            }
                            state = next;
                        }
                    }
                }
                Op::Reset { provider_idx, clear_pending } => {
                    let target = provider_idx.map(|i| policies[(i % 2) as usize].name.clone());
                    let upd = reset_providers(
                        &state,
                        &PrResetOptions { provider: target, clear_pending },
                        &c,
                    ).unwrap();
                    if let Some(next) = upd.next_state {
                        for cleared in upd.outcome.cleared_pending {
                            if let Some(id) = active_debit_by_pr.remove(&cleared.pr_number) {
                                debits[id].state = LedgerDebitState::Kept;
                            }
                        }
                        state = next;
                    }
                }
                Op::AdoptOrphan { pr_num, sha_id, provider_idx, attempt } => {
                    let pol = &policies[(provider_idx % 2) as usize];
                    comment_seq += 1;
                    let upd = adopt_orphaned_marker(
                        &state,
                        &OrphanedMarker {
                            repository_id: REPO_ID,
                            pr_number: pr(pr_num),
                            sha: sha(sha_id),
                            provider: Some(pol.name.clone()),
                            attempt,
                            comment_id: comment_seq,
                            created_at: now,
                            pr_author: "alice".to_owned(),
                        },
                        Some(pol),
                        &c,
                    ).unwrap();
                    if let Some(next) = upd.next_state {
                        if let Some(old) = state.pending_dispatches.get(&pr(pr_num))
                            && next.pending_dispatches.get(&pr(pr_num)).is_none_or(|r| r.target() != old.target())
                            && let Some(id) = active_debit_by_pr.remove(&pr(pr_num))
                        {
                            debits[id].state = LedgerDebitState::Kept;
                        }
                        state = next;
                    }
                }
            }

            for (name, pstate) in &state.providers {
                if let Some(ws) = pstate.monthly_window_start {
                    let expected = expected_window_count(&debits, name, ws);
                    prop_assert_eq!(pstate.monthly_count, expected);
                } else {
                    prop_assert_eq!(pstate.monthly_count, 0);
                }
            }
            let bytes = state.to_json_bytes().unwrap();
            let reparsed = PrState::from_json_bytes(&bytes).unwrap();
            prop_assert_eq!(&reparsed, &state);
        }
    }

    /// Invariant 2 (06 §5): No automatic transition ever dispatches another provider
    /// while an active `Submitting` or `Unconfirmed` receipt exists for the same
    /// `(pr, sha)`, OR after an `Uncertain` / `NoOp` disposition (including subsequent
    /// automatic dispatch calls for that SHA while retained in the ledger).
    #[test]
    fn prop_no_auto_cascade_during_uncertainty(
        ops in prop::collection::vec(arb_op(3), 1..=60)
    ) {
        let mut now = utc(2026, 12, 17, 12, 0, 0);
        let p0 = policy_for(0, Some(10_000), 1);
        let p1 = policy_for(1, Some(10_000), 1);
        let policies = [p0, p1];
        let cfg: BTreeMap<_, _> = policies.iter().map(|p| (p.name.clone(), p.limits)).collect();
        let routing = RoutingPolicy::default();
        let comp = CompactionConfig::default();
        let mut state = PrState::empty_for_repo(REPO_ID, now);
        let policy_by_name = |name: &ProviderName| -> &ProviderPolicy {
            policies.iter().find(|p| &p.name == name).unwrap()
        };

        for op in ops {
            let c = TransitionContext {
                configured_providers: &cfg,
                routing: &routing,
                compaction: &comp,
                now,
                dry_run: false,
            };

            // 1. Active Submitting/Unconfirmed receipts block every automatic dispatch for (pr, sha).
            for receipt in state.pending_dispatches.values() {
                if matches!(receipt.status, AttemptStatus::Submitting | AttemptStatus::Unconfirmed) {
                    let plan = select_dispatch_candidate(
                        &state,
                        &DispatchRequest {
                            repository_id: REPO_ID,
                            pr_number: receipt.pr_number,
                            head_sha: receipt.sha.clone(),
                            pr_author: receipt.pr_author.clone(),
                            manual: false,
                        },
                        &policies,
                        &routing,
                        now,
                    ).unwrap();
                    prop_assert!(
                        matches!(plan, DispatchPlan::AlreadyPending { .. }),
                        "expected AlreadyPending, got {plan:?}"
                    );
                    for pol in &policies {
                        let sub = begin_submit(
                            &state,
                            &SubmitRequest {
                                repository_id: REPO_ID,
                                pr_number: receipt.pr_number,
                                sha: receipt.sha.clone(),
                                pr_author: receipt.pr_author.clone(),
                                baselines: Default::default(),
                                manual: false,
                            },
                            pol,
                            &c,
                        ).unwrap();
                        prop_assert_eq!(sub.next_state, None);
                        prop_assert!(
                            matches!(sub.outcome, BeginSubmitOutcome::AlreadyPending { .. }),
                            "expected AlreadyPending, got {:?}",
                            sub.outcome
                        );
                    }
                }
            }

            // 2. Persisted Uncertain / NoOp ledger entries block subsequent automatic dispatches
            //    (and NoOp blocks manual dispatches too).
            for entry in &state.attempt_ledger {
                if let Some(term) = entry.terminal_state {
                    let plan_auto = select_dispatch_candidate(
                        &state,
                        &DispatchRequest {
                            repository_id: REPO_ID,
                            pr_number: entry.pr_number,
                            head_sha: entry.sha.clone(),
                            pr_author: "alice".to_owned(),
                            manual: false,
                        },
                        &policies,
                        &routing,
                        now,
                    ).unwrap();
                    prop_assert!(
                        matches!(plan_auto, DispatchPlan::TerminalForSha { state: s, .. } if s == term),
                        "expected TerminalForSha({term:?}) on auto select, got {plan_auto:?}"
                    );
                    for pol in &policies {
                        let sub_auto = begin_submit(
                            &state,
                            &SubmitRequest {
                                repository_id: REPO_ID,
                                pr_number: entry.pr_number,
                                sha: entry.sha.clone(),
                                pr_author: "alice".to_owned(),
                                baselines: Default::default(),
                                manual: false,
                            },
                            pol,
                            &c,
                        ).unwrap();
                        prop_assert_eq!(sub_auto.next_state, None);
                        prop_assert_eq!(sub_auto.outcome, BeginSubmitOutcome::TerminalForSha { state: term });
                        if term == LedgerTerminalState::NoOp {
                            let sub_manual = begin_submit(
                                &state,
                                &SubmitRequest {
                                    repository_id: REPO_ID,
                                    pr_number: entry.pr_number,
                                    sha: entry.sha.clone(),
                                    pr_author: "alice".to_owned(),
                                    baselines: Default::default(),
                                    manual: true,
                                },
                                pol,
                                &c,
                            ).unwrap();
                            prop_assert_eq!(sub_manual.next_state, None);
                            prop_assert_eq!(
                                sub_manual.outcome,
                                BeginSubmitOutcome::TerminalForSha { state: LedgerTerminalState::NoOp }
                            );
                        }
                    }
                }
            }

            match op {
                Op::AdvanceSecs(s) => now += TimeDelta::seconds(s as i64),
                Op::AdvanceToNextMonth => now = next_month_start(now),
                Op::Submit { pr_num, sha_id, provider_idx, author_idx, manual, commit_save } => {
                    let pol = &policies[(provider_idx % 2) as usize];
                    let upd = begin_submit(
                        &state,
                        &SubmitRequest {
                            repository_id: REPO_ID,
                            pr_number: pr(pr_num),
                            sha: sha(sha_id),
                            pr_author: author_for(author_idx).to_owned(),
                            baselines: Default::default(),
                            manual,
                        },
                        pol,
                        &c,
                    ).unwrap();
                    if commit_save && let Some(next) = upd.next_state {
                        state = next;
                    }
                }
                Op::TriggerAccepted { pr_num, override_offset_secs, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let upd = apply_trigger_result(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &TriggerResult::Accepted {
                                trigger_comment_id: Some(1),
                                dispatched_at_override: Some(now + TimeDelta::seconds(override_offset_secs)),
                                remote_review_id: None,
                            },
                            policy_by_name(&cur.provider),
                            &c,
                        ).unwrap();
                        prop_assert!(!upd.outcome.should_cascade());
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::TriggerAmbiguous { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let upd = apply_trigger_result(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &TriggerResult::Ambiguous { reason: "transient_failure".to_owned() },
                            policy_by_name(&cur.provider),
                            &c,
                        ).unwrap();
                        prop_assert!(!upd.outcome.should_cascade());
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::TriggerRejected { pr_num, disp, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let expected_term = match disp {
                            DispKind::Uncertain => Some(LedgerTerminalState::Uncertain),
                            DispKind::NoOp => Some(LedgerTerminalState::NoOp),
                            _ => None,
                        };
                        let no_cascade_expected = matches!(
                            disp,
                            DispKind::Uncertain | DispKind::NoOp | DispKind::Succeeded(_)
                        );
                        let upd = apply_trigger_result(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &TriggerResult::Rejected(disp.into_disposition()),
                            policy_by_name(&cur.provider),
                            &c,
                        ).unwrap();
                        if no_cascade_expected {
                            prop_assert!(!upd.outcome.should_cascade());
                        }
                        if commit_save && let Some(next) = upd.next_state {
                            if cur.status == AttemptStatus::Submitting && let Some(term) = expected_term {
                                prop_assert_eq!(
                                    next.ledger_entry(cur.pr_number, &cur.sha).and_then(|e| e.terminal_state),
                                    Some(term)
                                );
                            }
                            state = next;
                        }
                    }
                }
                Op::ReconcileWaiting { pr_num, incomplete, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let was_unconfirmed = matches!(
                            cur.status,
                            AttemptStatus::Submitting | AttemptStatus::Unconfirmed
                        );
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::Probed {
                                verdict: ProbeVerdict::Waiting,
                                incomplete_evidence_reason: incomplete.then(|| "issue_comments_truncated".to_owned()),
                            },
                            Some(policy_by_name(&cur.provider)),
                            &c,
                        ).unwrap();
                        if was_unconfirmed || incomplete {
                            prop_assert!(!upd.outcome.should_cascade);
                        }
                        if matches!(
                            upd.outcome.settlement,
                            ReconcileSettlement::Resolved {
                                disposition: AttemptDisposition::Uncertain { .. },
                                ..
                            }
                        ) {
                            prop_assert!(!upd.outcome.should_cascade);
                            if let Some(ref next) = upd.next_state {
                                prop_assert_eq!(
                                    next.ledger_entry(cur.pr_number, &cur.sha).and_then(|e| e.terminal_state),
                                    Some(LedgerTerminalState::Uncertain)
                                );
                            }
                        }
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReconcileInProgress { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::Probed {
                                verdict: ProbeVerdict::InProgress { evidence: "in_progress".to_owned() },
                                incomplete_evidence_reason: None,
                            },
                            Some(policy_by_name(&cur.provider)),
                            &c,
                        ).unwrap();
                        if matches!(upd.outcome.settlement, ReconcileSettlement::InProgress { .. }) {
                            prop_assert!(!upd.outcome.should_cascade);
                        }
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReconcileMarker { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::TrustedMarkerFound { comment_id: 2, created_at: now },
                            Some(policy_by_name(&cur.provider)),
                            &c,
                        ).unwrap();
                        prop_assert!(!upd.outcome.should_cascade);
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReconcileResolved { pr_num, disp, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let expected_term = match disp {
                            DispKind::Uncertain => Some(LedgerTerminalState::Uncertain),
                            DispKind::NoOp => Some(LedgerTerminalState::NoOp),
                            _ => None,
                        };
                        let no_cascade_expected = matches!(
                            disp,
                            DispKind::Uncertain | DispKind::NoOp | DispKind::Succeeded(_)
                        );
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::Probed {
                                verdict: ProbeVerdict::Resolved(disp.into_disposition()),
                                incomplete_evidence_reason: None,
                            },
                            Some(policy_by_name(&cur.provider)),
                            &c,
                        ).unwrap();
                        if no_cascade_expected {
                            prop_assert!(!upd.outcome.should_cascade);
                        }
                        if commit_save && let Some(next) = upd.next_state {
                            if let Some(term) = expected_term {
                                prop_assert_eq!(
                                    next.ledger_entry(cur.pr_number, &cur.sha).and_then(|e| e.terminal_state),
                                    Some(term)
                                );
                            }
                            state = next;
                        }
                    }
                }
                Op::ReconcileEvict { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let upd = reconcile_pending(
                            &state,
                            pr(pr_num),
                            cur.target(),
                            &ReconcileEvent::Evict { reason: EvictionReason::PrClosed },
                            Some(policy_by_name(&cur.provider)),
                            &c,
                        ).unwrap();
                        prop_assert!(!upd.outcome.should_cascade);
                        if commit_save && let Some(next) = upd.next_state {
                            state = next;
                        }
                    }
                }
                Op::Reset { provider_idx, clear_pending } => {
                    let target = provider_idx.map(|i| policies[(i % 2) as usize].name.clone());
                    let upd = reset_providers(&state, &PrResetOptions { provider: target, clear_pending }, &c).unwrap();
                    if let Some(next) = upd.next_state {
                        state = next;
                    }
                }
                Op::ReplayStaleTrigger { .. }
                | Op::ReplayStaleReconcile { .. }
                | Op::AdoptOrphan { .. } => {}
            }
        }
    }

    /// Invariant 3 (06 §5): No operation on PR A (including tight `max_bytes`
    /// compaction or resetting provider X) ever deletes PR B's pending receipt,
    /// alters/deletes provider Y's existing non-zero `cleared_before_attempt`
    /// watermark, or invalidates provider Y's marker adoption eligibility.
    #[test]
    fn prop_cross_pr_isolation_under_tight_compaction_and_scoped_resets(
        tight_budget in 500usize..=6_000,
        ops in prop::collection::vec(arb_op(1), 1..=40),
    ) {
        let mut now = utc(2026, 12, 17, 12, 0, 0);
        let px = policy_for(0, Some(10_000), 1); // coderabbit (operated on & reset)
        let py = policy_for(1, Some(10_000), 1); // greptile (owns PR B)
        let policies = [px.clone(), py.clone()];
        let cfg: BTreeMap<_, _> = policies.iter().map(|p| (p.name.clone(), p.limits)).collect();
        let routing = RoutingPolicy::default();
        let comp = CompactionConfig {
            max_bytes: tight_budget,
            reserve_headroom_bytes: 512,
            ledger_ttl_days: 30,
            max_ledger_entries: 4,
        };

        // Seed PR B (pr=999) pending on provider Y at attempt 3 with an existing
        // non-zero watermark `cleared_before_attempt["999:<sha>"] = 2`.
        let init_c = TransitionContext {
            configured_providers: &cfg,
            routing: &routing,
            compaction: &CompactionConfig::default(),
            now,
            dry_run: false,
        };
        let mut state = PrState::empty_for_repo(REPO_ID, now);
        state.revision = 1;
        let pr_b_sha = sha(99);
        let pr_b_key = ledger_key(pr(999), &pr_b_sha);
        state.attempt_ledger.push(AttemptLedgerEntry {
            pr_number: pr(999),
            sha: pr_b_sha.clone(),
            last_attempt: 3,
            attempted_providers: vec![py.name.clone()],
            completed_provider: None,
            terminal_state: None,
            exhausted_notified: false,
            updated_at: now,
        });
        let pr_b_receipt = PendingReceipt {
            attempt_id: format_attempt_id(pr(999), &pr_b_sha, 3),
            pr_number: pr(999),
            sha: pr_b_sha.clone(),
            provider: py.name.clone(),
            provider_kind: py.kind,
            trigger_mode: py.trigger_mode,
            attempt: 3,
            status: AttemptStatus::Submitting,
            pr_author: "bob".to_owned(),
            dispatched_at: now,
            first_in_progress_at: None,
            trigger_comment_id: None,
            baseline_check_run_id: None,
            baseline_status_id: None,
            baseline_review_id: None,
            remote_review_id: None,
            charged_window_start: Some(utc(2026, 12, 1, 0, 0, 0)),
            charged_credits: 1,
            reservation_settled: false,
        };
        state.pending_dispatches.insert(pr(999), pr_b_receipt.clone());
        let mut py_state = PrProviderState {
            monthly_window_start: Some(utc(2026, 12, 1, 0, 0, 0)),
            monthly_count: 1,
            dispatch_timestamps: vec![now],
            ..PrProviderState::default()
        };
        py_state.cleared_before_attempt.insert(pr_b_key.clone(), 2);
        state.providers.insert(py.name.clone(), py_state);

        // Sanity-check initial seeded state passes strict deserialization.
        prop_assert!(PrState::from_json_bytes(&state.to_json_bytes().unwrap()).is_ok());
        let _ = init_c;

        for op in ops {
            let c = TransitionContext {
                configured_providers: &cfg,
                routing: &routing,
                compaction: &comp,
                now,
                dry_run: false,
            };
            let prev = state.clone();
            let res: Result<Option<PrState>, StateError> = match op {
                Op::AdvanceSecs(s) => {
                    now += TimeDelta::seconds(s as i64);
                    Ok(None)
                }
                Op::AdvanceToNextMonth => {
                    now = next_month_start(now);
                    Ok(None)
                }
                Op::Submit { sha_id, author_idx, manual, commit_save, .. } => {
                    begin_submit(
                        &state,
                        &SubmitRequest {
                            repository_id: REPO_ID,
                            pr_number: pr(1),
                            sha: sha(sha_id),
                            pr_author: author_for(author_idx).to_owned(),
                            baselines: Default::default(),
                            manual,
                        },
                        &px,
                        &c,
                    ).map(|u| if commit_save { u.next_state } else { None })
                }
                Op::TriggerAccepted { override_offset_secs, commit_save, .. } => {
                    let s1 = sha(1);
                    let fallback_aid = format_attempt_id(pr(1), &s1, 1);
                    let cur = state.pending_dispatches.get(&pr(1));
                    let target = match cur {
                        Some(r) => r.target(),
                        None => ReceiptTarget { attempt_id: &fallback_aid, sha: &s1, provider: &px.name },
                    };
                    apply_trigger_result(
                        &state,
                        pr(1),
                        target,
                        &TriggerResult::Accepted {
                            trigger_comment_id: Some(10),
                            dispatched_at_override: Some(now + TimeDelta::seconds(override_offset_secs)),
                            remote_review_id: None,
                        },
                        &px,
                        &c,
                    ).map(|u| if commit_save { u.next_state } else { None })
                }
                Op::TriggerRejected { disp, commit_save, .. } => {
                    let s1 = sha(1);
                    let fallback_aid = format_attempt_id(pr(1), &s1, 1);
                    let cur = state.pending_dispatches.get(&pr(1));
                    let target = match cur {
                        Some(r) => r.target(),
                        None => ReceiptTarget { attempt_id: &fallback_aid, sha: &s1, provider: &px.name },
                    };
                    apply_trigger_result(
                        &state,
                        pr(1),
                        target,
                        &TriggerResult::Rejected(disp.into_disposition()),
                        &px,
                        &c,
                    ).map(|u| if commit_save { u.next_state } else { None })
                }
                Op::ReconcileWaiting { incomplete, commit_save, .. } => {
                    let s1 = sha(1);
                    let fallback_aid = format_attempt_id(pr(1), &s1, 1);
                    let cur = state.pending_dispatches.get(&pr(1));
                    let target = match cur {
                        Some(r) => r.target(),
                        None => ReceiptTarget { attempt_id: &fallback_aid, sha: &s1, provider: &px.name },
                    };
                    reconcile_pending(
                        &state,
                        pr(1),
                        target,
                        &ReconcileEvent::Probed {
                            verdict: ProbeVerdict::Waiting,
                            incomplete_evidence_reason: incomplete.then(|| "issue_comments_truncated".to_owned()),
                        },
                        Some(&px),
                        &c,
                    ).map(|u| if commit_save { u.next_state } else { None })
                }
                Op::ReconcileResolved { disp, commit_save, .. } => {
                    let s1 = sha(1);
                    let fallback_aid = format_attempt_id(pr(1), &s1, 1);
                    let cur = state.pending_dispatches.get(&pr(1));
                    let target = match cur {
                        Some(r) => r.target(),
                        None => ReceiptTarget { attempt_id: &fallback_aid, sha: &s1, provider: &px.name },
                    };
                    reconcile_pending(
                        &state,
                        pr(1),
                        target,
                        &ReconcileEvent::Probed {
                            verdict: ProbeVerdict::Resolved(disp.into_disposition()),
                            incomplete_evidence_reason: None,
                        },
                        Some(&px),
                        &c,
                    ).map(|u| if commit_save { u.next_state } else { None })
                }
                Op::Reset { clear_pending, .. } => {
                    // Strictly scoped to provider X (coderabbit).
                    reset_providers(
                        &state,
                        &PrResetOptions {
                            provider: Some(px.name.clone()),
                            clear_pending,
                        },
                        &c,
                    ).map(|u| u.next_state)
                }
                _ => Ok(None),
            };

            match res {
                Ok(Some(next)) => state = next,
                Ok(None) | Err(StateError::BudgetExceeded { .. }) => {
                    prop_assert_eq!(&state, &prev);
                }
                Err(other) => prop_assert!(false, "unexpected error: {other:?}"),
            }

            // PR B's pending receipt and referenced ledger entry are NEVER deleted or altered.
            prop_assert_eq!(state.pending_dispatches.get(&pr(999)), Some(&pr_b_receipt));
            prop_assert!(state.ledger_entry(pr(999), &pr_b_sha).is_some());
            // Provider Y's existing non-zero watermark `2` is neither deleted nor increased by X's resets.
            prop_assert_eq!(state.cleared_before_attempt(&py.name, pr(999), &pr_b_sha), 2);
            prop_assert_eq!(
                state.providers[&py.name].cleared_before_attempt.get(&pr_b_key).copied(),
                Some(2)
            );
            // Actually invoke marker adoption on PR B: live pending `Submitting` adopts trusted marker attempt=3.
            let dry_c = TransitionContext {
                configured_providers: &cfg,
                routing: &routing,
                compaction: &CompactionConfig::default(),
                now,
                dry_run: true,
            };
            let adopt_live = reconcile_pending(
                &state,
                pr(999),
                pr_b_receipt.target(),
                &ReconcileEvent::TrustedMarkerFound { comment_id: 555, created_at: now },
                Some(&py),
                &dry_c,
            ).unwrap();
            prop_assert!(
                matches!(adopt_live.outcome.settlement, ReconcileSettlement::Adopted { .. }),
                "expected Adopted for provider Y marker attempt=3, got {:?}",
                adopt_live.outcome
            );
            // And `adopt_orphaned_marker` (on a hypothetical clone where Y's pending receipt was lost
            // and Y hadn't been recorded in attempted_providers yet) rejects attempt=2 (watermark)
            // and accepts attempt=3!
            let mut probe_state = state.clone();
            probe_state.pending_dispatches.remove(&pr(999));
            probe_state.ledger_entry_mut(pr(999), &pr_b_sha).unwrap().attempted_providers.clear();
            let old_marker = adopt_orphaned_marker(
                &probe_state,
                &OrphanedMarker {
                    repository_id: REPO_ID,
                    pr_number: pr(999),
                    sha: pr_b_sha.clone(),
                    provider: Some(py.name.clone()),
                    attempt: 2,
                    comment_id: 554,
                    created_at: now,
                    pr_author: "bob".to_owned(),
                },
                Some(&py),
                &dry_c,
            ).unwrap();
            prop_assert_eq!(
                old_marker.outcome,
                AdoptMarkerOutcome::Ignored { reason: "cleared_before_attempt" }
            );
            let new_marker = adopt_orphaned_marker(
                &probe_state,
                &OrphanedMarker {
                    repository_id: REPO_ID,
                    pr_number: pr(999),
                    sha: pr_b_sha.clone(),
                    provider: Some(py.name.clone()),
                    attempt: 3,
                    comment_id: 555,
                    created_at: now,
                    pr_author: "bob".to_owned(),
                },
                Some(&py),
                &dry_c,
            ).unwrap();
            prop_assert!(
                matches!(new_marker.outcome, AdoptMarkerOutcome::Adopted { .. }),
                "expected Adopted for orphan attempt=3, got {:?}",
                new_marker.outcome
            );
        }

        // Direct compaction under an impossible budget leaves state untouched and keeps PR B.
        let mut copy = state.clone();
        let impossible = CompactionConfig {
            max_bytes: 10,
            reserve_headroom_bytes: 0,
            ledger_ttl_days: 0,
            max_ledger_entries: 0,
        };
        let err = compact_pr_state(&mut copy, &cfg, &impossible, CompactionMode::Standard, now).unwrap_err();
        prop_assert!(
            matches!(err, StateError::BudgetExceeded { .. }),
            "expected BudgetExceeded, got {err:?}"
        );
        prop_assert_eq!(copy, state);
    }

    /// Strict `dry_run` invariance and compaction idempotency/determinism,
    /// including unconfigured orphan providers with `> 1h` timestamps that
    /// become disposable during step 2.
    #[test]
    fn prop_dry_run_never_mutates_and_compaction_is_idempotent(
        ops in prop::collection::vec(arb_op(4), 1..=40),
        orphan_ts_count in 0usize..=10,
        orphan_age_hours in 2i64..=100,
        budget in 1_000usize..=44_000,
    ) {
        let mut now = utc(2026, 12, 17, 12, 0, 0);
        let p0 = policy_for(0, Some(100), 1);
        let p1 = policy_for(1, None, 1);
        let policies = [p0, p1];
        let cfg: BTreeMap<_, _> = policies.iter().map(|p| (p.name.clone(), p.limits)).collect();
        let routing = RoutingPolicy::default();
        let comp = CompactionConfig::default();
        let mut state = PrState::empty_for_repo(REPO_ID, now);
        let mut seen_receipts: Vec<PendingReceipt> = Vec::new();
        let mut comment_seq = 1u64;

        for op in ops {
            let dry_c = TransitionContext {
                configured_providers: &cfg,
                routing: &routing,
                compaction: &comp,
                now,
                dry_run: true,
            };
            let live_c = TransitionContext {
                configured_providers: &cfg,
                routing: &routing,
                compaction: &comp,
                now,
                dry_run: false,
            };
            let snapshot = state.clone();

            match op {
                Op::AdvanceSecs(s) => now += TimeDelta::seconds(s as i64),
                Op::AdvanceToNextMonth => now = next_month_start(now),
                Op::Submit { pr_num, sha_id, provider_idx, author_idx, manual, commit_save } => {
                    let pol = &policies[(provider_idx % 2) as usize];
                    let req = SubmitRequest {
                        repository_id: REPO_ID,
                        pr_number: pr(pr_num),
                        sha: sha(sha_id),
                        pr_author: author_for(author_idx).to_owned(),
                        baselines: Default::default(),
                        manual,
                    };
                    let dry = begin_submit(&state, &req, pol, &dry_c).unwrap();
                    prop_assert_eq!(dry.next_state, None);
                    prop_assert_eq!(&state, &snapshot);
                    let live = begin_submit(&state, &req, pol, &live_c).unwrap();
                    if commit_save && let Some(next) = live.next_state {
                        if let BeginSubmitOutcome::Submitting { receipt, .. } = live.outcome {
                            seen_receipts.push(receipt);
                        }
                        state = next;
                    }
                }
                Op::TriggerAccepted { pr_num, override_offset_secs, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policies.iter().find(|p| p.name == cur.provider).unwrap();
                        comment_seq += 1;
                        let result = TriggerResult::Accepted {
                            trigger_comment_id: Some(comment_seq),
                            dispatched_at_override: Some(now + TimeDelta::seconds(override_offset_secs)),
                            remote_review_id: Some(format!("rev-{comment_seq}")),
                        };
                        let dry = apply_trigger_result(&state, pr(pr_num), cur.target(), &result, pol, &dry_c).unwrap();
                        prop_assert_eq!(dry.next_state, None);
                        prop_assert_eq!(&state, &snapshot);
                        let live = apply_trigger_result(&state, pr(pr_num), cur.target(), &result, pol, &live_c).unwrap();
                        prop_assert_eq!(dry.outcome, live.outcome);
                        if commit_save && let Some(next) = live.next_state {
                            state = next;
                        }
                    }
                }
                Op::TriggerAmbiguous { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policies.iter().find(|p| p.name == cur.provider).unwrap();
                        let result = TriggerResult::Ambiguous {
                            reason: "transient_failure".to_owned(),
                        };
                        let dry = apply_trigger_result(&state, pr(pr_num), cur.target(), &result, pol, &dry_c).unwrap();
                        prop_assert_eq!(dry.next_state, None);
                        prop_assert_eq!(&state, &snapshot);
                        let live = apply_trigger_result(&state, pr(pr_num), cur.target(), &result, pol, &live_c).unwrap();
                        prop_assert_eq!(dry.outcome, live.outcome);
                        if commit_save && let Some(next) = live.next_state {
                            state = next;
                        }
                    }
                }
                Op::TriggerRejected { pr_num, disp, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policies.iter().find(|p| p.name == cur.provider).unwrap();
                        let result = TriggerResult::Rejected(disp.into_disposition());
                        let dry = apply_trigger_result(&state, pr(pr_num), cur.target(), &result, pol, &dry_c).unwrap();
                        prop_assert_eq!(dry.next_state, None);
                        prop_assert_eq!(&state, &snapshot);
                        let live = apply_trigger_result(&state, pr(pr_num), cur.target(), &result, pol, &live_c).unwrap();
                        prop_assert_eq!(dry.outcome, live.outcome);
                        if commit_save && let Some(next) = live.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReplayStaleTrigger { seen_idx, disp } => {
                    if !seen_receipts.is_empty() {
                        let old = &seen_receipts[seen_idx % seen_receipts.len()];
                        let is_live_submitting = state
                            .pending_dispatches
                            .get(&old.pr_number)
                            .is_some_and(|r| r.target() == old.target() && r.status == AttemptStatus::Submitting);
                        if !is_live_submitting {
                            let pol = policies.iter().find(|p| p.name == old.provider).unwrap();
                            let result = TriggerResult::Rejected(disp.into_disposition());
                            let dry = apply_trigger_result(&state, old.pr_number, old.target(), &result, pol, &dry_c).unwrap();
                            prop_assert_eq!(dry.next_state, None);
                            prop_assert_eq!(&state, &snapshot);
                            let live = apply_trigger_result(&state, old.pr_number, old.target(), &result, pol, &live_c).unwrap();
                            prop_assert_eq!(&dry.outcome, &live.outcome);
                            prop_assert_eq!(live.next_state, None);
                            prop_assert_eq!(live.outcome, TriggerTransition::NoOpStaleReceipt);
                        }
                    }
                }
                Op::ReplayStaleReconcile { seen_idx, disp } => {
                    if !seen_receipts.is_empty() {
                        let old = &seen_receipts[seen_idx % seen_receipts.len()];
                        let is_live_same = state
                            .pending_dispatches
                            .get(&old.pr_number)
                            .is_some_and(|r| r.target() == old.target());
                        if !is_live_same {
                            let pol = policies.iter().find(|p| p.name == old.provider);
                            let ev = ReconcileEvent::Probed {
                                verdict: ProbeVerdict::Resolved(disp.into_disposition()),
                                incomplete_evidence_reason: None,
                            };
                            let dry = reconcile_pending(&state, old.pr_number, old.target(), &ev, pol, &dry_c).unwrap();
                            prop_assert_eq!(dry.next_state, None);
                            prop_assert_eq!(&state, &snapshot);
                            let live = reconcile_pending(&state, old.pr_number, old.target(), &ev, pol, &live_c).unwrap();
                            prop_assert_eq!(&dry.outcome, &live.outcome);
                            prop_assert_eq!(live.next_state, None);
                            prop_assert_eq!(live.outcome.settlement, ReconcileSettlement::NoPending);
                        }
                    }
                }
                Op::ReconcileWaiting { pr_num, incomplete, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policies.iter().find(|p| p.name == cur.provider);
                        let ev = ReconcileEvent::Probed {
                            verdict: ProbeVerdict::Waiting,
                            incomplete_evidence_reason: incomplete.then(|| "issue_comments_truncated".to_owned()),
                        };
                        let dry = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &dry_c).unwrap();
                        prop_assert_eq!(dry.next_state, None);
                        prop_assert_eq!(&state, &snapshot);
                        let live = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &live_c).unwrap();
                        prop_assert_eq!(dry.outcome, live.outcome);
                        if commit_save && let Some(next) = live.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReconcileInProgress { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policies.iter().find(|p| p.name == cur.provider);
                        let ev = ReconcileEvent::Probed {
                            verdict: ProbeVerdict::InProgress { evidence: "in_progress".to_owned() },
                            incomplete_evidence_reason: None,
                        };
                        let dry = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &dry_c).unwrap();
                        prop_assert_eq!(dry.next_state, None);
                        prop_assert_eq!(&state, &snapshot);
                        let live = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &live_c).unwrap();
                        prop_assert_eq!(dry.outcome, live.outcome);
                        if commit_save && let Some(next) = live.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReconcileMarker { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policies.iter().find(|p| p.name == cur.provider);
                        comment_seq += 1;
                        let ev = ReconcileEvent::TrustedMarkerFound {
                            comment_id: comment_seq,
                            created_at: now,
                        };
                        let dry = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &dry_c).unwrap();
                        prop_assert_eq!(dry.next_state, None);
                        prop_assert_eq!(&state, &snapshot);
                        let live = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &live_c).unwrap();
                        prop_assert_eq!(dry.outcome, live.outcome);
                        if commit_save && let Some(next) = live.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReconcileResolved { pr_num, disp, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policies.iter().find(|p| p.name == cur.provider);
                        let ev = ReconcileEvent::Probed {
                            verdict: ProbeVerdict::Resolved(disp.into_disposition()),
                            incomplete_evidence_reason: None,
                        };
                        let dry = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &dry_c).unwrap();
                        prop_assert_eq!(dry.next_state, None);
                        prop_assert_eq!(&state, &snapshot);
                        let live = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &live_c).unwrap();
                        prop_assert_eq!(dry.outcome, live.outcome);
                        if commit_save && let Some(next) = live.next_state {
                            state = next;
                        }
                    }
                }
                Op::ReconcileEvict { pr_num, commit_save } => {
                    if let Some(cur) = state.pending_dispatches.get(&pr(pr_num)).cloned() {
                        let pol = policies.iter().find(|p| p.name == cur.provider);
                        let ev = ReconcileEvent::Evict {
                            reason: EvictionReason::HeadShaChanged,
                        };
                        let dry = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &dry_c).unwrap();
                        prop_assert_eq!(dry.next_state, None);
                        prop_assert_eq!(&state, &snapshot);
                        let live = reconcile_pending(&state, pr(pr_num), cur.target(), &ev, pol, &live_c).unwrap();
                        prop_assert_eq!(dry.outcome, live.outcome);
                        if commit_save && let Some(next) = live.next_state {
                            state = next;
                        }
                    }
                }
                Op::Reset { provider_idx, clear_pending } => {
                    let opts = PrResetOptions {
                        provider: provider_idx.map(|i| policies[(i % 2) as usize].name.clone()),
                        clear_pending,
                    };
                    let dry = reset_providers(&state, &opts, &dry_c).unwrap();
                    prop_assert_eq!(dry.next_state, None);
                    prop_assert_eq!(&state, &snapshot);
                    let live = reset_providers(&state, &opts, &live_c).unwrap();
                    prop_assert_eq!(dry.outcome, live.outcome);
                    if let Some(next) = live.next_state {
                        state = next;
                    }
                }
                Op::AdoptOrphan { pr_num, sha_id, provider_idx, attempt } => {
                    let pol = &policies[(provider_idx % 2) as usize];
                    comment_seq += 1;
                    let marker = OrphanedMarker {
                        repository_id: REPO_ID,
                        pr_number: pr(pr_num),
                        sha: sha(sha_id),
                        provider: Some(pol.name.clone()),
                        attempt,
                        comment_id: comment_seq,
                        created_at: now,
                        pr_author: "alice".to_owned(),
                    };
                    let dry = adopt_orphaned_marker(&state, &marker, Some(pol), &dry_c).unwrap();
                    prop_assert_eq!(dry.next_state, None);
                    prop_assert_eq!(&state, &snapshot);
                    let live = adopt_orphaned_marker(&state, &marker, Some(pol), &live_c).unwrap();
                    prop_assert_eq!(dry.outcome, live.outcome);
                    if let Some(next) = live.next_state {
                        state = next;
                    }
                }
            }
        }

        // Inject an unconfigured orphan provider with `> 1h` timestamps so step 2
        // trimming -> orphan drop idempotency is exercised under arbitrary budgets.
        if orphan_ts_count > 0 {
            let mut orphan = PrProviderState::default();
            for i in 0..orphan_ts_count {
                orphan
                    .dispatch_timestamps
                    .push(now - TimeDelta::hours(orphan_age_hours) - TimeDelta::seconds(i as i64));
            }
            state.providers.insert(pname("retired_orphan"), orphan);
        }

        let pending_before: BTreeSet<PrNumber> = state.pending_dispatches.keys().copied().collect();
        let test_comp = CompactionConfig {
            max_bytes: budget,
            reserve_headroom_bytes: 256,
            ledger_ttl_days: 30,
            max_ledger_entries: 10,
        };
        for mode in [CompactionMode::Standard, CompactionMode::ReserveSubmitting] {
            let mut a = state.clone();
            let mut b = state.clone();
            let ra = compact_pr_state(&mut a, &cfg, &test_comp, mode, now);
            let rb = compact_pr_state(&mut b, &cfg, &test_comp, mode, now);
            prop_assert_eq!(ra.is_ok(), rb.is_ok());
            prop_assert_eq!(a.to_json_bytes().unwrap(), b.to_json_bytes().unwrap());
            let pending_after: BTreeSet<PrNumber> = a.pending_dispatches.keys().copied().collect();
            prop_assert_eq!(&pending_before, &pending_after);
            if ra.is_ok() {
                let bytes_1 = a.to_json_bytes().unwrap();
                let expected_limit = match mode {
                    CompactionMode::Standard => budget,
                    CompactionMode::ReserveSubmitting => {
                        budget.saturating_sub(test_comp.reserve_headroom_bytes)
                    }
                };
                prop_assert!(bytes_1.len() <= expected_limit);
                compact_pr_state(&mut a, &cfg, &test_comp, mode, now).unwrap();
                prop_assert_eq!(a.to_json_bytes().unwrap(), bytes_1);
            }
        }
    }
}
