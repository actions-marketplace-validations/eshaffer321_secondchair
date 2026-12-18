//! Domain error taxonomy and CLI exit-code mapping.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::error::Category as JsonErrorCategory;
use thiserror::Error;

use crate::types::{BucketId, ProviderName};

/// Documented CLI process exit codes (see `docs/design/04-adapters-cli-and-actions.md`).
pub mod exit_code {
    pub const SUCCESS: u8 = 0;
    pub const RUNTIME: u8 = 1;
    pub const USAGE_OR_VALIDATION: u8 = 2;
    pub const OVERWRITE_OR_SYMLINK: u8 = 3;
    pub const SYNC_DRIFT: u8 = 4;
    pub const AUTH: u8 = 5;
    pub const ALL_EXHAUSTED: u8 = 6;
    pub const ALL_PROVIDERS_FAILED: u8 = 7;
}

/// Input, identifier, or configuration validation errors (exit code `2`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error(
        "invalid repository slug {0:?}: expected `owner/name` with [A-Za-z0-9._-]+ (excluding `.` and `..`)"
    )]
    InvalidRepoSlug(String),

    #[error("invalid commit SHA {0:?}: expected 40 or 64 lowercase hex characters")]
    InvalidSha(String),

    #[error("invalid pull request number {0:?}: expected a positive integer")]
    InvalidPrNumber(String),

    #[error("invalid provider name {0:?}: expected `^[a-z0-9][a-z0-9_-]{{0,62}}$` and not `none`")]
    InvalidProviderName(String),

    #[error("invalid bucket ID {0:?}: expected `^[a-z0-9][a-z0-9_-]{{0,62}}$` and not `none`")]
    InvalidBucketId(String),

    #[error("invalid reset day {0:?}: expected an integer in 1..=28")]
    InvalidResetDay(String),

    #[error("unsupported schema_version {found}: expected {expected}")]
    UnsupportedSchemaVersion { found: u32, expected: u32 },

    #[error("invalid {field}: quota cap must be at least 1")]
    ZeroCap { field: String },

    #[error("invalid {field}: {value} exceeds maximum allowed cap {max}")]
    CapTooLarge { field: String, value: u32, max: u32 },

    #[error("invalid {field}: {value} minutes is outside allowed range {min}..={max}")]
    InvalidCooldownRange {
        field: String,
        value: u64,
        min: u64,
        max: u64,
    },

    #[error("invalid {field}: {value} seconds is outside allowed range {min}..={max}")]
    InvalidTimeoutRange {
        field: String,
        value: u64,
        min: u64,
        max: u64,
    },

    #[error(
        "invalid max_stdin_bytes for profile `{profile}`: {value} is outside allowed range {min}..={max}"
    )]
    InvalidMaxStdinBytes {
        profile: ProviderName,
        value: usize,
        min: usize,
        max: usize,
    },

    #[error("profile `{profile}` must specify a non-empty `argv` executable")]
    EmptyArgv { profile: ProviderName },

    #[error("profile `{profile}` has invalid `argv`: {reason}")]
    InvalidArgv {
        profile: ProviderName,
        reason: &'static str,
    },

    #[error("profile `{profile}` uses forbidden shell executable {command:?} in `argv[0]`")]
    ShellCommandForbidden {
        profile: ProviderName,
        command: String,
    },

    /// Intentionally omits the raw rejected value so an accidentally pasted
    /// secret is never echoed into error messages or logs.
    #[error(
        "invalid environment variable name in {field}: expected `^[A-Z_][A-Z0-9_]*$` (provide a variable name, not a secret value)"
    )]
    InvalidEnvVarName { field: String },

    #[error(
        "profile `{profile}` cannot include exit code 0 in `rate_limit_exit_codes` (exit 0 is always treated as completed)"
    )]
    ZeroRateLimitExitCode { profile: ProviderName },

    #[error(
        "profile `{profile}` cannot include an empty or whitespace-only entry in `rate_limit_patterns`"
    )]
    EmptyRateLimitPattern { profile: ProviderName },

    #[error(
        "invalid `state_file`: path must be non-empty, absolute, and name a file (`~` is not expanded)"
    )]
    InvalidStateFilePath,

    #[error("unknown profile `{profile}` referenced in {location}")]
    UnknownProfile {
        profile: ProviderName,
        location: String,
    },

    #[error("duplicate profile `{profile}` referenced in {location}")]
    DuplicateProfileInOrder {
        profile: ProviderName,
        location: String,
    },

    #[error(
        "profiles `{first_profile}` and `{second_profile}` share bucket `{bucket}` with conflicting `{field}`"
    )]
    IncompatibleBucketQuota {
        bucket: BucketId,
        first_profile: ProviderName,
        second_profile: ProviderName,
        field: &'static str,
    },

    #[error("unsupported `--state-backend {backend}` for `{command}`: {detail}")]
    UnsupportedBackendForCommand {
        command: &'static str,
        backend: &'static str,
        detail: &'static str,
    },

    #[error(
        "`secondchair run` cannot execute inside GitHub Actions (GITHUB_ACTIONS=true); local review subprocesses are local-only in v1"
    )]
    RunDisallowedInCi,

    #[error("invalid `{flag}`: path must not be empty")]
    EmptyPathFlag { flag: &'static str },

    #[error(
        "invalid `--state-file`: path must be non-empty, name a file, and not start with `~` (`~` is not expanded)"
    )]
    InvalidStateFileFlag,

    #[error(
        "cannot determine default user config path: set an absolute XDG_CONFIG_HOME or HOME (Windows: APPDATA), or pass --user-config"
    )]
    UnresolvableUserConfigPath,

    #[error(
        "cannot determine default local state path: set an absolute XDG_STATE_HOME or HOME (Windows: LOCALAPPDATA), configure state_file, or pass --state-file"
    )]
    UnresolvableStateFilePath,

    #[error(
        "cannot determine default base branch (checked origin/HEAD, main, master); pass --base <branch>"
    )]
    UnresolvableBaseRef,

    #[error(
        "invalid `--base` reference: must be non-empty, contain no NUL or newline bytes, and not start with `-`"
    )]
    InvalidBaseRef,

    #[error("the argument `--verbose` cannot be used with `--quiet`")]
    ConflictingVerbosityFlags,
}

impl ValidationError {
    /// Returns the numeric CLI exit code for this error (`2`).
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        exit_code::USAGE_OR_VALIDATION
    }

    /// Returns the `std::process::ExitCode` for this error (`2`).
    #[must_use]
    pub fn process_exit_code(&self) -> ExitCode {
        ExitCode::from(self.exit_code())
    }
}

/// Errors returned when loading, parsing, or validating configuration files (exit code `2`).
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("configuration file not found: {}", path.display())]
    NotFound { path: PathBuf },

    /// Returned when a semi-trusted repository configuration path is a symlink.
    ///
    /// Distinct from Milestone 3's `SyncError::SymlinkRefused` (exit code `3`);
    /// configuration loading failures uniformly exit with code `2`.
    #[error("refusing to load symlinked repository configuration: {}", path.display())]
    SymlinkRefused { path: PathBuf },

    #[error("failed to read configuration file {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Sanitized TOML parse error.
    ///
    /// Deliberately does **not** retain the underlying `toml::de::Error` (whose
    /// `Display` and `Debug` representations can embed source snippets, raw
    /// field values, or the entire TOML document) and restricts `message` to a
    /// `&'static str` so runtime input bytes can never leak into logs or
    /// error output.
    #[error(
        "failed to parse TOML configuration{}{}: {message}",
        display_path_suffix(path),
        display_location(*line, *column)
    )]
    TomlParse {
        path: Option<PathBuf>,
        line: Option<usize>,
        column: Option<usize>,
        message: &'static str,
    },

    #[error(transparent)]
    Validation(#[from] ValidationError),
}

impl ConfigError {
    /// Builds a sanitized [`ConfigError::TomlParse`] without retaining raw input.
    #[must_use]
    pub(crate) fn from_toml_error(
        path: Option<PathBuf>,
        input: &str,
        err: &toml::de::Error,
    ) -> Self {
        let (line, column) = err
            .span()
            .map(|span| byte_offset_to_line_col(input, span.start))
            .unzip();
        Self::TomlParse {
            path,
            line,
            column,
            message: sanitize_toml_error_message(err.message()),
        }
    }

    /// Returns the numeric CLI exit code for this error (`2`).
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        exit_code::USAGE_OR_VALIDATION
    }

    /// Returns the `std::process::ExitCode` for this error (`2`).
    #[must_use]
    pub fn process_exit_code(&self) -> ExitCode {
        ExitCode::from(self.exit_code())
    }
}

/// Errors returned when loading, locking, parsing, compacting, or persisting state (exit code `1`).
///
/// Network/store variants (`Conflict`, `GitHub(GitHubError)`) are deferred until
/// Slice 1B.2 (`GithubActionsVarStore`).
#[derive(Debug, Error)]
pub enum StateError {
    #[error("state file I/O error at {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to acquire state lock {}: {source}", path.display())]
    Lock {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Returned when the state file or its sidecar lock file is a symlink.
    ///
    /// Distinct from Milestone 3's `SyncError::SymlinkRefused` (exit code `3`);
    /// local state errors uniformly exit with code `1`.
    #[error("refusing to use symlinked state path: {}", path.display())]
    SymlinkRefused { path: PathBuf },

    /// Sanitized JSON serialization or deserialization error.
    ///
    /// Deliberately does **not** retain the underlying `serde_json::Error`
    /// (whose `Display` and `Debug` representations can embed raw keys or
    /// values from the file) and restricts `message` to a `&'static str` so
    /// runtime input bytes can never leak into logs or error output.
    #[error(
        "state JSON error{}{}: {message}",
        display_path_suffix(path),
        display_location(*line, *column)
    )]
    Serialize {
        path: Option<PathBuf>,
        line: Option<usize>,
        column: Option<usize>,
        message: &'static str,
    },

    #[error("unsupported state schema_version {0}: expected 1")]
    UnsupportedSchemaVersion(u32),

    #[error("state repository_id mismatch: expected {expected}, found {actual}")]
    RepositoryMismatch { expected: u64, actual: u64 },

    #[error("state exceeds size budget: {bytes} bytes (max {max_bytes} bytes)")]
    BudgetExceeded { bytes: usize, max_bytes: usize },

    /// Returned when a `spawn_blocking` state operation is cancelled or panics.
    ///
    /// Restricts `reason` to a `&'static str` so panic payloads cannot leak.
    #[error("background state task failed: {reason}")]
    BlockingTask { reason: &'static str },
}

impl StateError {
    /// Builds a sanitized [`StateError::Serialize`] from a `serde_json` decode error
    /// without retaining raw JSON input.
    #[must_use]
    pub(crate) fn from_json_error(path: Option<PathBuf>, err: &serde_json::Error) -> Self {
        let line = NonZeroUsize::new(err.line()).map(NonZeroUsize::get);
        let column = line.and_then(|_| NonZeroUsize::new(err.column()).map(NonZeroUsize::get));
        Self::Serialize {
            path,
            line,
            column,
            message: sanitize_json_error(err),
        }
    }

    /// Builds a sanitized [`StateError::Serialize`] from a `serde_json` encode error
    /// without retaining raw state values.
    #[must_use]
    pub(crate) fn from_json_encode_error(path: Option<PathBuf>, _err: &serde_json::Error) -> Self {
        Self::Serialize {
            path,
            line: None,
            column: None,
            message: "failed to serialize state as JSON",
        }
    }

    /// Builds a sanitized [`StateError::BlockingTask`] from a Tokio `JoinError`
    /// without retaining panic payloads.
    #[must_use]
    pub(crate) fn from_join_error(err: &tokio::task::JoinError) -> Self {
        Self::BlockingTask {
            reason: if err.is_cancelled() {
                "blocking state operation was cancelled"
            } else {
                "blocking state operation panicked"
            },
        }
    }

    /// Returns a copy of this error with `path` attached when currently unset.
    #[must_use]
    pub(crate) fn with_path_if_none(self, path: &std::path::Path) -> Self {
        match self {
            Self::Serialize {
                path: None,
                line,
                column,
                message,
            } => Self::Serialize {
                path: Some(path.to_path_buf()),
                line,
                column,
                message,
            },
            other => other,
        }
    }

    /// Returns the numeric CLI exit code for this error (`1`).
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        exit_code::RUNTIME
    }

    /// Returns the `std::process::ExitCode` for this error (`1`).
    #[must_use]
    pub fn process_exit_code(&self) -> ExitCode {
        ExitCode::from(self.exit_code())
    }
}

fn byte_offset_to_line_col(input: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(input.len());
    let mut line = 1usize;
    let mut column = 1usize;
    for (idx, ch) in input.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

fn sanitize_toml_error_message(msg: &str) -> &'static str {
    sanitize_serde_data_message(msg).unwrap_or("invalid TOML syntax or structure")
}

fn sanitize_json_error(err: &serde_json::Error) -> &'static str {
    match err.classify() {
        JsonErrorCategory::Eof => "unexpected end of JSON input",
        JsonErrorCategory::Syntax => "invalid JSON syntax",
        JsonErrorCategory::Io => "JSON I/O error",
        JsonErrorCategory::Data => {
            let rendered = err.to_string();
            sanitize_serde_data_message(&rendered).unwrap_or("invalid JSON structure or value")
        }
    }
}

fn sanitize_serde_data_message(msg: &str) -> Option<&'static str> {
    let msg = msg.strip_prefix("state JSON error: ").unwrap_or(msg);
    if msg.starts_with("missing field `schema_version`") {
        return Some("missing required field `schema_version`");
    }
    if msg.starts_with("missing field `kind`") {
        return Some("missing required field `kind`");
    }
    if msg.starts_with("missing field `bucket`") {
        return Some("missing required field `bucket`");
    }
    if msg.starts_with("missing field `argv`") {
        return Some("missing required field `argv`");
    }
    if msg.starts_with("missing field `updated_at`") {
        return Some("missing required field `updated_at`");
    }
    if msg.starts_with("missing field `buckets`") {
        return Some("missing required field `buckets`");
    }
    if msg.starts_with("missing field `active_reservations`") {
        return Some("missing required field `active_reservations`");
    }
    if msg.starts_with("missing field `id`") {
        return Some("missing required field `id`");
    }
    if msg.starts_with("missing field `created_at`") {
        return Some("missing required field `created_at`");
    }
    if msg.starts_with("missing field `credits`") {
        return Some("missing required field `credits`");
    }
    if msg.starts_with("missing field `repository_id`") {
        return Some("missing required field `repository_id`");
    }
    if msg.starts_with("missing field `revision`") {
        return Some("missing required field `revision`");
    }
    if msg.starts_with("missing field `providers`") {
        return Some("missing required field `providers`");
    }
    if msg.starts_with("missing field `pending_dispatches`") {
        return Some("missing required field `pending_dispatches`");
    }
    if msg.starts_with("missing field `attempt_ledger`") {
        return Some("missing required field `attempt_ledger`");
    }

    let mapped = if msg.starts_with("missing field ") {
        "missing required field"
    } else if msg.starts_with("unknown field ") {
        "unknown field"
    } else if msg.starts_with("unknown variant ") {
        "unknown variant"
    } else if msg.starts_with("duplicate field ") || msg.starts_with("duplicate key") {
        "duplicate field"
    } else if msg.starts_with("invalid type:") {
        "invalid value type"
    } else if msg.starts_with("invalid value:") {
        "invalid value"
    } else if msg.starts_with("invalid length") {
        "invalid length"
    } else if msg.starts_with("invalid provider name ") {
        "invalid provider name (expected `^[a-z0-9][a-z0-9_-]{0,62}$` and not `none`)"
    } else if msg.starts_with("invalid bucket ID ") {
        "invalid bucket ID (expected `^[a-z0-9][a-z0-9_-]{0,62}$` and not `none`)"
    } else if msg.starts_with("invalid reset day ") {
        "invalid reset day (expected an integer in 1..=28)"
    } else if msg.starts_with("invalid repository slug ") {
        "invalid repository slug"
    } else if msg.starts_with("invalid commit SHA ") {
        "invalid commit SHA"
    } else if msg.starts_with("invalid pull request number ") {
        "invalid pull request number"
    } else if msg.starts_with("reservation ID must not be empty") {
        "reservation ID must not be empty"
    } else if msg.starts_with("active reservation map key does not match") {
        "active reservation map key does not match reservation id"
    } else if msg.starts_with("monthly_count must be zero when monthly_window_start is unset") {
        "monthly_count must be zero when monthly_window_start is unset"
    } else if msg.starts_with("monthly_window_start must be 00:00:00Z on day 1..=28") {
        "monthly_window_start must be 00:00:00Z on day 1..=28"
    } else if msg.starts_with("cooldown metadata requires cooldown_until") {
        "cooldown metadata requires cooldown_until"
    } else if msg.starts_with("reservation credits must be zero when window_start is unset") {
        "reservation credits must be zero when window_start is unset"
    } else if msg.starts_with("reservation window_start must be 00:00:00Z on day 1..=28") {
        "reservation window_start must be 00:00:00Z on day 1..=28"
    } else if msg.starts_with("reservation expires_at must not precede created_at") {
        "reservation expires_at must not precede created_at"
    } else if msg.starts_with("unsupported state schema_version ") {
        "unsupported state schema_version"
    } else {
        sanitize_pr_state_validation_message(msg)?
    };
    Some(mapped)
}

fn sanitize_pr_state_validation_message(msg: &str) -> Option<&'static str> {
    let msg = msg.strip_prefix("state JSON error: ").unwrap_or(msg);
    const ALLOWED: &[&str] = &[
        "exhausted_reason requires exhausted_until",
        "stored reason must be an allowlisted static or vendor-enum phrase",
        "stored reason must be non-empty and at most 160 ASCII-printable characters",
        "PR author login must be non-empty, lowercase ASCII without whitespace, and at most 128 characters",
        "cleared_before_attempt key must be formatted as `<pr>:<sha>`",
        "cleared_before_attempt watermark must be at least 1",
        "pending dispatch map key does not match receipt pr_number",
        "pending receipt attempt must be at least 1",
        "pending receipt attempt_id does not match `pr<n>-<sha8>-a<attempt>`",
        "pending receipt charged_credits must be zero when charged_window_start is unset",
        "pending receipt charged_window_start must be 00:00:00Z on day 1..=28",
        "pending receipt remote_review_id must be non-empty ASCII without whitespace and at most 160 characters",
        "pending receipt provider_kind must be a remote PR provider kind",
        "pending receipt has no matching attempt_ledger entry",
        "pending receipt attempt exceeds attempt_ledger last_attempt",
        "pending receipt provider missing from attempt_ledger attempted_providers",
        "pending receipt cannot coexist with completed or terminal ledger entry",
        "duplicate (pr_number, sha) entry in attempt_ledger",
        "duplicate provider in attempt_ledger attempted_providers",
        "attempt_ledger cannot set both completed_provider and terminal_state",
        "attempt_ledger last_attempt must be at least 1 when providers were attempted, completed, or terminated",
        "reconcile policy provider does not match receipt provider",
        "trigger policy provider does not match receipt provider",
    ];
    ALLOWED
        .iter()
        .copied()
        .find(|&prefix| msg.starts_with(prefix))
}

fn display_path_suffix(path: &Option<PathBuf>) -> String {
    match path {
        Some(p) => format!(" {}", p.display()),
        None => String::new(),
    }
}

fn display_location(line: Option<usize>, column: Option<usize>) -> String {
    match (line, column) {
        (Some(line), Some(column)) => format!(" (line {line}, column {column})"),
        (Some(line), None) => format!(" (line {line})"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_and_config_errors_map_to_exit_code_2() {
        let profile = ProviderName::try_from("missing").unwrap();
        let validation = ValidationError::UnknownProfile {
            profile,
            location: ".secondchair.toml [local].profiles".to_owned(),
        };
        assert_eq!(validation.exit_code(), 2);

        let config_err = ConfigError::Validation(validation);
        assert_eq!(config_err.exit_code(), 2);

        let not_found = ConfigError::NotFound {
            path: PathBuf::from("/nonexistent/config.toml"),
        };
        assert_eq!(not_found.exit_code(), 2);

        let symlink = ConfigError::SymlinkRefused {
            path: PathBuf::from("/repo/.secondchair.toml"),
        };
        assert_eq!(symlink.exit_code(), 2);
    }

    #[test]
    fn state_errors_map_to_exit_code_1_and_sanitize_json_errors() {
        use std::error::Error as _;

        let sentinel = "sk-state-secret-sentinel-98765";
        let raw_err = serde_json::from_str::<serde::de::IgnoredAny>(&format!(
            "{{\"schema_version\": 1, \"bad\": \"{sentinel}"
        ))
        .unwrap_err();
        let err = StateError::from_json_error(Some(PathBuf::from("/tmp/state.json")), &raw_err);
        assert_eq!(err.exit_code(), 1);
        assert!(err.source().is_none());
        let rendered = format!("{err} | {err:?}");
        assert!(!rendered.contains(sentinel), "leaked sentinel: {rendered}");

        let variants: [StateError; 7] = [
            StateError::Io {
                path: PathBuf::from("/tmp/state.json"),
                source: std::io::Error::other("io"),
            },
            StateError::Lock {
                path: PathBuf::from("/tmp/state.json.lock"),
                source: std::io::Error::other("lock"),
            },
            StateError::SymlinkRefused {
                path: PathBuf::from("/tmp/state.json"),
            },
            StateError::UnsupportedSchemaVersion(99),
            StateError::RepositoryMismatch {
                expected: 123,
                actual: 456,
            },
            StateError::BudgetExceeded {
                bytes: 45_000,
                max_bytes: 44_000,
            },
            StateError::BlockingTask {
                reason: "blocking state operation panicked",
            },
        ];
        for variant in variants {
            assert_eq!(variant.exit_code(), 1);
        }
    }

    #[test]
    fn invalid_env_var_error_message_never_embeds_secret_value() {
        let err = ValidationError::InvalidEnvVarName {
            field: "profiles.claude.api_key_env".to_owned(),
        };
        let rendered = format!("{err} | {err:?}");
        assert!(rendered.contains("profiles.claude.api_key_env"));
        assert!(rendered.contains("^[A-Z_][A-Z0-9_]*$"));
    }

    #[test]
    fn byte_offset_to_line_col_handles_multiline_utf8_and_bounds() {
        let input = "a = 1\nb = \"é\"\nc = 3";
        assert_eq!(byte_offset_to_line_col(input, 0), (1, 1));
        assert_eq!(byte_offset_to_line_col(input, 6), (2, 1));
        // 'é' starts at byte 11 (2 bytes: 11, 12); column 6 is 'é'.
        assert_eq!(byte_offset_to_line_col(input, 11), (2, 6));
        assert_eq!(byte_offset_to_line_col(input, 12), (2, 7));
        assert_eq!(byte_offset_to_line_col(input, 13), (2, 7));
        assert_eq!(byte_offset_to_line_col(input, 15), (3, 1));
        assert_eq!(byte_offset_to_line_col(input, 999), (3, 6));
    }
}
