//! Domain error taxonomy and CLI exit-code mapping.

use std::path::PathBuf;
use std::process::ExitCode;

use thiserror::Error;

use crate::types::ProviderName;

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

    #[error("invalid `state_file`: path must be non-empty and absolute (`~` is not expanded)")]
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
    match msg {
        "missing field `schema_version`" => return "missing required field `schema_version`",
        "missing field `kind`" => return "missing required field `kind`",
        "missing field `bucket`" => return "missing required field `bucket`",
        "missing field `argv`" => return "missing required field `argv`",
        _ => {}
    }

    if msg.starts_with("missing field ") {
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
    } else {
        "invalid TOML syntax or structure"
    }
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
