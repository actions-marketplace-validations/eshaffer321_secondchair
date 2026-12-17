//! Structured `coderabbit review --agent` NDJSON local adapter.
//!
//! Parses NDJSON events from `stdout` per `docs/design/04-adapters-cli-and-actions.md`:
//! - `type: "heartbeat"` is ignored (liveness).
//! - `type: "complete"`, `status: "review_completed"` → [`LocalOutcome::Completed`]
//!   with `reused` forwarded and `review_skipped: false`.
//! - `type: "complete"`, `status: "review_skipped"` → [`LocalOutcome::Completed`]
//!   with `reused: false` and `review_skipped: true`.
//! - `type: "action_required"` (`status: "awaiting_confirmation"` for paid
//!   credits) → [`LocalOutcome::RateLimited`] with
//!   [`LimitScope::RollingWindow`] and [`PAID_CREDITS_CONFIRMATION_REASON`].
//!   Paid credits are never auto-authorized.
//! - Exit `2` (severity `--gate`) → [`LocalOutcome::GateFailed`] (counts as
//!   completed; does not cascade).
//! - Exit `1` (or other non-zero) or `type: "error"` → checked against anchored
//!   rate-limit templates → [`LocalOutcome::RateLimited`], else
//!   [`LocalOutcome::FailedTransient`] preserving `partial_stdout`.
//! - If `argv` omits `--agent`, logs a `tracing::warn!` and falls back to
//!   exit-code handling (`0` = `Completed`, `2` = `GateFailed`, non-zero =
//!   anchored `RateLimited` or `FailedTransient`).

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tracing::warn;

use crate::config::{CodeRabbitCliProfile, StdinMode};
use crate::local::subprocess::{
    SubprocessOutcome, SubprocessSpec, format_signal_reason, non_empty, run_subprocess,
};
use crate::local::{LocalAdapter, LocalOutcome, LocalRuntime};
use crate::types::{BucketId, LimitScope, ProviderName};

/// Canonical static [`LocalOutcome::RateLimited`] reason emitted when
/// `coderabbit-cli` requests confirmation to spend paid credits.
///
/// Mapped by [`crate::local::run_local`] to
/// [`crate::local::state::CooldownReason::PaidCreditsConfirmationRequired`].
pub const PAID_CREDITS_CONFIRMATION_REASON: &str = "paid_credits_confirmation_required";

const BILLING_CYCLE_TEMPLATES: &[&str] = &[
    "monthly limit reached",
    "monthly limit exceeded",
    "billing cycle limit",
    "billing limit reached",
    "billing limit exceeded",
    "credits exhausted",
    "credits_exhausted",
    "credit limit reached",
    "credit limit exceeded",
    "free plan limit reached",
    "plan limit reached",
    "plan limit exceeded",
];

const ROLLING_RATE_LIMIT_TEMPLATES: &[&str] = &[
    "review rate limited",
    "rate limit exceeded",
    "rate limit reached",
    "rate limited",
    "rate_limit_exceeded",
    "rate_limited",
    "too many requests",
    "too_many_requests",
    "http 429",
    "429 too many requests",
    "quota exceeded",
    "quota_exceeded",
    "quota limit reached",
    "usage limit reached",
    "usage limit exceeded",
];

/// Local adapter wrapping the CodeRabbit CLI (`coderabbit review --agent`).
///
/// [`Debug`] delegates to [`CodeRabbitCliProfile`], which redacts `argv`,
/// `api_key_env`, and `env_passthrough`.
#[derive(Debug, Clone)]
pub struct CodeRabbitCliAdapter {
    profile_id: ProviderName,
    profile: CodeRabbitCliProfile,
}

impl CodeRabbitCliAdapter {
    /// Creates a new [`CodeRabbitCliAdapter`] for `profile_id` and `profile`.
    #[must_use]
    pub const fn new(profile_id: ProviderName, profile: CodeRabbitCliProfile) -> Self {
        Self {
            profile_id,
            profile,
        }
    }

    fn classify(&self, agent_mode: bool, outcome: SubprocessOutcome) -> LocalOutcome {
        match outcome {
            SubprocessOutcome::TimedOut { stdout, .. } => LocalOutcome::FailedTransient {
                reason: "coderabbit-cli timed out".to_owned(),
                partial_stdout: non_empty(stdout),
            },
            SubprocessOutcome::ConfigError { reason } => LocalOutcome::FailedConfig { reason },
            SubprocessOutcome::IoError { reason } => LocalOutcome::FailedTransient {
                reason,
                partial_stdout: None,
            },
            SubprocessOutcome::Exited {
                exit_code: None,
                signal,
                stdout,
                ..
            } => LocalOutcome::FailedTransient {
                reason: format_signal_reason("coderabbit-cli", signal),
                partial_stdout: non_empty(stdout),
            },
            SubprocessOutcome::Exited {
                exit_code: Some(code),
                stdout,
                stderr,
                stdout_truncated,
                duration_ms,
                ..
            } => {
                if agent_mode {
                    self.classify_agent(code, stdout, stderr, stdout_truncated, duration_ms)
                } else {
                    classify_plain_exit(code, stdout, stderr, duration_ms)
                }
            }
        }
    }

    fn classify_agent(
        &self,
        exit_code: i32,
        stdout: String,
        stderr: String,
        stdout_truncated: bool,
        duration_ms: u64,
    ) -> LocalOutcome {
        let terminal = parse_ndjson_terminal(&stdout);

        match terminal {
            Some(TerminalEvent::ActionRequiredPaidCredits) => {
                return LocalOutcome::RateLimited {
                    retry_after: None,
                    scope: LimitScope::RollingWindow,
                    reason: PAID_CREDITS_CONFIRMATION_REASON.to_owned(),
                };
            }
            Some(TerminalEvent::ActionRequiredOther) => {
                return LocalOutcome::FailedConfig {
                    reason: "coderabbit-cli requires interactive user action".to_owned(),
                };
            }
            Some(TerminalEvent::Error { messages }) => {
                if let Some(scope) = match_rate_limit_in_error(&messages, &stderr) {
                    return rate_limited_outcome(scope);
                }
                let reason = if exit_code == 0 {
                    "coderabbit-cli emitted an error event".to_owned()
                } else {
                    format!("coderabbit-cli exited with status {exit_code}")
                };
                return LocalOutcome::FailedTransient {
                    reason,
                    partial_stdout: non_empty(stdout),
                };
            }
            Some(TerminalEvent::UnknownCompleteStatus) => {
                if exit_code != 0
                    && exit_code != 2
                    && let Some(scope) = match_rate_limit_lines(&stderr)
                {
                    return rate_limited_outcome(scope);
                }
                return LocalOutcome::FailedTransient {
                    reason: "coderabbit-cli emitted an unrecognized or missing complete status"
                        .to_owned(),
                    partial_stdout: non_empty(stdout),
                };
            }
            Some(TerminalEvent::Completed { .. }) | None => {}
        }

        if exit_code == 2 {
            return LocalOutcome::GateFailed {
                exit_code: 2,
                stdout,
                stderr,
                duration_ms,
            };
        }

        if exit_code == 0 {
            if let Some(TerminalEvent::Completed {
                reused,
                review_skipped,
            }) = terminal
            {
                return LocalOutcome::Completed {
                    exit_code: 0,
                    stdout,
                    stderr,
                    duration_ms,
                    reused,
                    review_skipped,
                };
            }
            if stdout_truncated {
                warn!(
                    profile = %self.profile_id,
                    "coderabbit-cli stdout was truncated at the 10 MiB cap before a terminal NDJSON event was observed; treating exit 0 as completed"
                );
                return LocalOutcome::Completed {
                    exit_code: 0,
                    stdout,
                    stderr,
                    duration_ms,
                    reused: false,
                    review_skipped: false,
                };
            }
            return LocalOutcome::FailedTransient {
                reason: "coderabbit-cli exited 0 without emitting a terminal NDJSON event"
                    .to_owned(),
                partial_stdout: non_empty(stdout),
            };
        }

        if let Some(scope) = match_rate_limit_lines(&stderr) {
            return rate_limited_outcome(scope);
        }

        LocalOutcome::FailedTransient {
            reason: format!("coderabbit-cli exited with status {exit_code}"),
            partial_stdout: non_empty(stdout),
        }
    }
}

#[async_trait]
impl LocalAdapter for CodeRabbitCliAdapter {
    fn profile_id(&self) -> &ProviderName {
        &self.profile_id
    }

    fn bucket(&self) -> &BucketId {
        &self.profile.bucket
    }

    async fn run(&self, rt: &LocalRuntime, timeout: Duration) -> LocalOutcome {
        let agent_mode = has_agent_flag(&self.profile.argv);
        if !agent_mode {
            warn!(
                profile = %self.profile_id,
                "coderabbit-cli profile argv omits `--agent`; falling back to exit-code handling"
            );
        }

        let spec = SubprocessSpec {
            argv: &self.profile.argv,
            stdin_mode: StdinMode::None,
            max_stdin_bytes: 0,
            env_passthrough: &self.profile.env_passthrough,
            api_key_env: self.profile.api_key_env.as_deref(),
        };
        let outcome = run_subprocess(&spec, rt, timeout).await;
        self.classify(agent_mode, outcome)
    }
}

fn has_agent_flag(argv: &[String]) -> bool {
    argv.iter()
        .skip(1)
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--agent")
}

fn classify_plain_exit(
    exit_code: i32,
    stdout: String,
    stderr: String,
    duration_ms: u64,
) -> LocalOutcome {
    match exit_code {
        0 => LocalOutcome::Completed {
            exit_code: 0,
            stdout,
            stderr,
            duration_ms,
            reused: false,
            review_skipped: false,
        },
        2 => LocalOutcome::GateFailed {
            exit_code: 2,
            stdout,
            stderr,
            duration_ms,
        },
        code => {
            let scope = match_rate_limit_lines(&stderr).or_else(|| {
                stdout
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .and_then(match_rate_limit_line)
            });
            if let Some(scope) = scope {
                rate_limited_outcome(scope)
            } else {
                LocalOutcome::FailedTransient {
                    reason: format!("coderabbit-cli exited with status {code}"),
                    partial_stdout: non_empty(stdout),
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct NdjsonEvent {
    #[serde(rename = "type")]
    kind: Option<String>,
    status: Option<String>,
    reused: Option<bool>,
    reason: Option<String>,
    message: Option<String>,
    code: Option<String>,
    error: Option<serde_json::Value>,
}

enum TerminalEvent {
    Completed { reused: bool, review_skipped: bool },
    UnknownCompleteStatus,
    ActionRequiredPaidCredits,
    ActionRequiredOther,
    Error { messages: Vec<String> },
}

fn parse_ndjson_terminal(stdout: &str) -> Option<TerminalEvent> {
    let mut terminal: Option<TerminalEvent> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<NdjsonEvent>(trimmed) else {
            continue;
        };
        let Some(kind) = event.kind.as_deref() else {
            continue;
        };
        let parsed = match kind {
            "heartbeat" => continue,
            "complete" => match event.status.as_deref() {
                Some("review_completed") => TerminalEvent::Completed {
                    reused: event.reused.unwrap_or(false),
                    review_skipped: false,
                },
                Some("review_skipped") => TerminalEvent::Completed {
                    reused: false,
                    review_skipped: true,
                },
                Some("error" | "failed") => TerminalEvent::Error {
                    messages: extract_error_messages(&event),
                },
                _ => TerminalEvent::UnknownCompleteStatus,
            },
            "action_required" => match event.status.as_deref() {
                None | Some("awaiting_confirmation") => TerminalEvent::ActionRequiredPaidCredits,
                Some(_) => TerminalEvent::ActionRequiredOther,
            },
            "error" => TerminalEvent::Error {
                messages: extract_error_messages(&event),
            },
            _ => continue,
        };

        // Never allow an earlier or trailing `Completed` (or an unknown
        // `complete` status) to mask `Error` or `ActionRequired`, and never
        // allow `Completed` to mask `UnknownCompleteStatus`.
        let replace = !matches!(
            (&terminal, &parsed),
            (
                Some(
                    TerminalEvent::Error { .. }
                        | TerminalEvent::ActionRequiredPaidCredits
                        | TerminalEvent::ActionRequiredOther
                        | TerminalEvent::UnknownCompleteStatus,
                ),
                TerminalEvent::Completed { .. },
            ) | (
                Some(
                    TerminalEvent::Error { .. }
                        | TerminalEvent::ActionRequiredPaidCredits
                        | TerminalEvent::ActionRequiredOther,
                ),
                TerminalEvent::UnknownCompleteStatus,
            )
        );
        if replace {
            terminal = Some(parsed);
        }
    }
    terminal
}

fn extract_error_messages(event: &NdjsonEvent) -> Vec<String> {
    let mut messages = Vec::new();
    for field in [&event.code, &event.message, &event.reason] {
        if let Some(value) = field
            && !value.trim().is_empty()
        {
            messages.push(value.clone());
        }
    }
    if let Some(error) = &event.error {
        match error {
            serde_json::Value::String(s) if !s.trim().is_empty() => messages.push(s.clone()),
            serde_json::Value::Object(map) => {
                for key in ["code", "message", "reason"] {
                    if let Some(serde_json::Value::String(s)) = map.get(key)
                        && !s.trim().is_empty()
                    {
                        messages.push(s.clone());
                    }
                }
            }
            _ => {}
        }
    }
    messages
}

fn match_rate_limit_in_error(messages: &[String], stderr: &str) -> Option<LimitScope> {
    for msg in messages {
        if let Some(scope) = match_rate_limit_lines(msg) {
            return Some(scope);
        }
    }
    match_rate_limit_lines(stderr)
}

fn match_rate_limit_lines(text: &str) -> Option<LimitScope> {
    for line in text.lines() {
        if let Some(scope) = match_rate_limit_line(line) {
            return Some(scope);
        }
    }
    None
}

/// Anchored start-of-line rate-limit template matcher.
///
/// Strips leading whitespace and at most one optional `error:` / `err:` prefix,
/// then requires an exact word-boundary-terminated prefix match against known
/// vendor templates so arbitrary prose or echoed code never triggers a false
/// rate-limit classification.
fn match_rate_limit_line(line: &str) -> Option<LimitScope> {
    let lower = line.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let normalized = lower
        .strip_prefix("error:")
        .or_else(|| lower.strip_prefix("err:"))
        .map(str::trim_start)
        .unwrap_or(lower.as_str());

    if matches_any_anchored(normalized, BILLING_CYCLE_TEMPLATES) {
        return Some(LimitScope::BillingCycle);
    }
    if matches_any_anchored(normalized, ROLLING_RATE_LIMIT_TEMPLATES) {
        return Some(LimitScope::RollingWindow);
    }
    None
}

fn matches_any_anchored(text: &str, templates: &[&str]) -> bool {
    templates.iter().any(|&template| {
        text.strip_prefix(template).is_some_and(|rest| {
            rest.is_empty()
                || !rest.as_bytes()[0].is_ascii_alphanumeric() && rest.as_bytes()[0] != b'_'
        })
    })
}

fn rate_limited_outcome(scope: LimitScope) -> LocalOutcome {
    let reason = match scope {
        LimitScope::BillingCycle => "coderabbit-cli billing cycle limit reached",
        LimitScope::FairUse => "coderabbit-cli fair-use limit reached",
        LimitScope::RollingWindow => "rate limited by coderabbit-cli",
    };
    LocalOutcome::RateLimited {
        retry_after: None,
        scope,
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::config::DEFAULT_CODERABBIT_ARGV;
    use crate::types::ResetDay;

    fn adapter() -> CodeRabbitCliAdapter {
        CodeRabbitCliAdapter::new(
            ProviderName::try_from("coderabbit-cli").unwrap(),
            CodeRabbitCliProfile {
                bucket: BucketId::try_from("coderabbit-cli").unwrap(),
                argv: DEFAULT_CODERABBIT_ARGV
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                hourly_cap: None,
                rolling_7d_cap: None,
                monthly_cap: None,
                reset_day: ResetDay::default(),
                credits_per_dispatch: NonZeroU32::MIN,
                cooldown_minutes_fallback: 60,
                timeout_seconds: 900,
                api_key_env: None,
                env_passthrough: vec![],
            },
        )
    }

    #[test]
    fn anchored_templates_ignore_unanchored_prose_and_code() {
        assert_eq!(
            match_rate_limit_line("Error: Review rate limited. Try again later."),
            Some(LimitScope::RollingWindow)
        );
        assert_eq!(
            match_rate_limit_line("  RATE_LIMIT_EXCEEDED "),
            Some(LimitScope::RollingWindow)
        );
        assert_eq!(
            match_rate_limit_line("Monthly limit reached for this account"),
            Some(LimitScope::BillingCycle)
        );
        assert_eq!(match_rate_limit_line("HTTP 4290 custom"), None);
        assert_eq!(match_rate_limit_line("rate_limited_helper"), None);
        assert_eq!(
            match_rate_limit_line("// comment mentioning rate limit exceeded"),
            None
        );
        assert_eq!(
            match_rate_limit_line("failed to parse: user wrote rate limit exceeded"),
            None
        );
    }

    #[test]
    fn agent_ndjson_handles_all_terminal_events_and_heartbeats() {
        let a = adapter();

        // review_completed with reused=false
        let completed = a.classify(
            true,
            SubprocessOutcome::Exited {
                exit_code: Some(0),
                signal: None,
                stdout: "{\"type\":\"heartbeat\"}\n{\"type\":\"complete\",\"status\":\"review_completed\",\"reused\":false}\n".to_owned(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 100,
            },
        );
        assert!(matches!(
            completed,
            LocalOutcome::Completed {
                reused: false,
                review_skipped: false,
                ..
            }
        ));

        // review_completed with reused=true
        let reused = a.classify(
            true,
            SubprocessOutcome::Exited {
                exit_code: Some(0),
                signal: None,
                stdout: "{\"type\":\"complete\",\"status\":\"review_completed\",\"reused\":true}\n"
                    .to_owned(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 10,
            },
        );
        assert!(matches!(
            reused,
            LocalOutcome::Completed {
                reused: true,
                review_skipped: false,
                ..
            }
        ));

        // review_skipped
        let skipped = a.classify(
            true,
            SubprocessOutcome::Exited {
                exit_code: Some(0),
                signal: None,
                stdout: "{\"type\":\"complete\",\"status\":\"review_skipped\"}\n".to_owned(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 5,
            },
        );
        assert!(matches!(
            skipped,
            LocalOutcome::Completed {
                reused: false,
                review_skipped: true,
                ..
            }
        ));

        // action_required awaiting_confirmation -> RateLimited
        let action = a.classify(
            true,
            SubprocessOutcome::Exited {
                exit_code: Some(0),
                signal: None,
                stdout: "{\"type\":\"action_required\",\"status\":\"awaiting_confirmation\"}\n"
                    .to_owned(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 5,
            },
        );
        assert!(matches!(
            action,
            LocalOutcome::RateLimited {
                scope: LimitScope::RollingWindow,
                ref reason,
                ..
            } if reason == PAID_CREDITS_CONFIRMATION_REASON
        ));

        // exit 2 -> GateFailed
        let gate = a.classify(
            true,
            SubprocessOutcome::Exited {
                exit_code: Some(2),
                signal: None,
                stdout: "{\"type\":\"complete\",\"status\":\"review_completed\"}\n".to_owned(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 20,
            },
        );
        assert!(matches!(
            gate,
            LocalOutcome::GateFailed { exit_code: 2, .. }
        ));

        // error event even with exit 0 preserves partial stdout & does not leak raw message
        let err_stdout = "{\"type\":\"finding\",\"id\":1}\n{\"type\":\"error\",\"message\":\"boom sk-sentinel\"}\n";
        let err = a.classify(
            true,
            SubprocessOutcome::Exited {
                exit_code: Some(0),
                signal: None,
                stdout: err_stdout.to_owned(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 15,
            },
        );
        assert!(matches!(
            err,
            LocalOutcome::FailedTransient {
                ref reason,
                partial_stdout: Some(ref s),
            } if !reason.contains("sk-sentinel") && s == err_stdout
        ));

        // error event with anchored rate limit -> RateLimited
        let rl = a.classify(
            true,
            SubprocessOutcome::Exited {
                exit_code: Some(1),
                signal: None,
                stdout:
                    "{\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"secret\"}\n"
                        .to_owned(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 15,
            },
        );
        assert!(matches!(
            rl,
            LocalOutcome::RateLimited {
                scope: LimitScope::RollingWindow,
                ref reason,
                ..
            } if !reason.contains("secret")
        ));
    }

    #[test]
    fn has_agent_flag_stops_at_double_dash() {
        assert!(has_agent_flag(&[
            "coderabbit".to_owned(),
            "review".to_owned(),
            "--agent".to_owned()
        ]));
        assert!(!has_agent_flag(&[
            "coderabbit".to_owned(),
            "review".to_owned(),
            "--".to_owned(),
            "--agent".to_owned()
        ]));
        assert!(!has_agent_flag(&["--agent".to_owned()]));
    }

    #[test]
    fn unknown_or_missing_complete_status_and_error_ordering_fail_safe() {
        let a = adapter();

        for payload in [
            "{\"type\":\"finding\",\"id\":7}\n{\"type\":\"complete\",\"status\":\"review_failed\"}\n",
            "{\"type\":\"finding\",\"id\":7}\n{\"type\":\"complete\"}\n",
        ] {
            let out = a.classify(
                true,
                SubprocessOutcome::Exited {
                    exit_code: Some(0),
                    signal: None,
                    stdout: payload.to_owned(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    duration_ms: 10,
                },
            );
            assert!(
                matches!(
                    out,
                    LocalOutcome::FailedTransient {
                        partial_stdout: Some(ref s),
                        ..
                    } if s == payload
                ),
                "expected FailedTransient for {payload:?}, got {out:?}"
            );
        }

        // error-then-complete and complete-then-error both preserve the error outcome.
        for payload in [
            "{\"type\":\"error\",\"message\":\"boom\"}\n{\"type\":\"complete\",\"status\":\"review_completed\"}\n",
            "{\"type\":\"complete\",\"status\":\"review_completed\"}\n{\"type\":\"error\",\"message\":\"boom\"}\n",
            "{\"type\":\"error\",\"message\":\"boom\"}\n{\"type\":\"complete\",\"status\":\"mystery\"}\n",
        ] {
            let out = a.classify(
                true,
                SubprocessOutcome::Exited {
                    exit_code: Some(0),
                    signal: None,
                    stdout: payload.to_owned(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    duration_ms: 10,
                },
            );
            assert!(
                matches!(
                    out,
                    LocalOutcome::FailedTransient {
                        partial_stdout: Some(_),
                        ..
                    }
                ),
                "expected FailedTransient for {payload:?}, got {out:?}"
            );
        }

        // Rate-limited error-then-complete stays RateLimited.
        let rl_then_ok = "{\"type\":\"error\",\"code\":\"rate_limit_exceeded\"}\n{\"type\":\"complete\",\"status\":\"review_completed\"}\n";
        assert!(matches!(
            a.classify(
                true,
                SubprocessOutcome::Exited {
                    exit_code: Some(0),
                    signal: None,
                    stdout: rl_then_ok.to_owned(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    duration_ms: 10,
                },
            ),
            LocalOutcome::RateLimited {
                scope: LimitScope::RollingWindow,
                ..
            }
        ));
    }
}
