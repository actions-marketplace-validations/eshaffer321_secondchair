//! Two-file, TOML-only configuration schemas and trust boundary.
//!
//! Executable local profiles (`argv`, `stdin_mode`, `env_passthrough`,
//! `api_key_env`, `bucket`, and optional `state_file`) live exclusively in
//! [`UserConfig`]. Repository-scoped [`RepoConfig`] (`.secondchair.toml`) is
//! semi-trusted and may only select approved profile IDs under `[local]`.

pub mod validate;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::env::EnvLookup;
use crate::error::{ConfigError, ValidationError};
use crate::types::{BucketId, ProviderKind, ProviderName, ResetDay};

/// Supported `schema_version` for both user and repository configuration files.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// Default filename for repository-scoped configuration.
pub const REPO_CONFIG_FILENAME: &str = ".secondchair.toml";

/// Default fallback cooldown duration in minutes when a vendor omits retry timing.
pub const DEFAULT_COOLDOWN_MINUTES_FALLBACK: u64 = 60;

/// Default timeout in seconds for `coderabbit-cli` profiles (15 minutes).
pub const DEFAULT_CODERABBIT_TIMEOUT_SECONDS: u64 = 900;

/// Default timeout in seconds for generic `command` profiles (5 minutes).
pub const DEFAULT_COMMAND_TIMEOUT_SECONDS: u64 = 300;

/// Default maximum byte size piped to child `stdin` in `git_diff` mode (2 MiB).
pub const DEFAULT_MAX_STDIN_BYTES: usize = 2 * 1024 * 1024;

/// Default `argv` for `coderabbit-cli` profiles when omitted.
pub const DEFAULT_CODERABBIT_ARGV: &[&str] =
    &["coderabbit", "review", "--agent", "--base", "{base}"];

/// Resolves the default platform path for `UserConfig`.
///
/// Every candidate base directory must be non-empty and absolute so a relative
/// environment setting (such as `HOME=.`) can never resolve inside a repository
/// checkout. Returns `None` (fail closed) when no valid directory is set.
///
/// - Unix: `$XDG_CONFIG_HOME/secondchair/config.toml`, falling back to
///   `$HOME/.config/secondchair/config.toml`.
/// - Windows: `%APPDATA%\secondchair\config.toml`.
#[must_use]
pub fn default_user_config_path(env: &dyn EnvLookup) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env.get("APPDATA")
            .filter(|dir| is_non_empty_absolute(dir))
            .map(|dir| PathBuf::from(dir).join("secondchair").join("config.toml"))
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = env.get("XDG_CONFIG_HOME")
            && is_non_empty_absolute(&xdg)
        {
            return Some(PathBuf::from(xdg).join("secondchair").join("config.toml"));
        }
        env.get("HOME")
            .filter(|home| is_non_empty_absolute(home))
            .map(|home| {
                PathBuf::from(home)
                    .join(".config")
                    .join("secondchair")
                    .join("config.toml")
            })
    }
}

pub(crate) fn is_non_empty_absolute(dir: &str) -> bool {
    !dir.is_empty() && Path::new(dir).is_absolute()
}

/// Returns `true` if `path` is non-empty, does not end with a raw path
/// separator (`/` on all platforms, plus `\` on Windows) or trailing `.`/`..`
/// segment, and has a final file-name component.
pub(crate) fn is_valid_state_file_name(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let Some(&last) = bytes.last() else {
        return false;
    };
    let trailing_sep = last == b'/' || (cfg!(windows) && last == b'\\');
    if trailing_sep || path.file_name().is_none() {
        return false;
    }
    let trailing_dot = bytes == b"."
        || bytes == b".."
        || bytes.ends_with(b"/.")
        || bytes.ends_with(b"/..")
        || (cfg!(windows) && (bytes.ends_with(b"\\.") || bytes.ends_with(b"\\..")));
    !trailing_dot
}

/// Trusted user-scoped configuration (`~/.config/secondchair/config.toml`).
///
/// Deserialization routes through a private raw schema and runs full validation
/// before returning a value. Prefer [`UserConfig::from_toml_str`] and
/// [`UserConfig::load`] over calling `toml::from_str` directly so parse errors
/// are sanitized and never retain raw TOML input.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawUserConfig")]
pub struct UserConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub default_order: Vec<ProviderName>,
    #[serde(default)]
    pub state_file: Option<PathBuf>,
    #[serde(default)]
    pub profiles: BTreeMap<ProviderName, LocalProfileConfig>,
}

impl UserConfig {
    /// Parses and validates a [`UserConfig`] from a TOML string with sanitized errors.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let raw: RawUserConfig =
            toml::from_str(input).map_err(|err| ConfigError::from_toml_error(None, input, &err))?;
        Ok(Self::try_from(raw)?)
    }

    /// Reads, parses, and validates a [`UserConfig`] from disk with sanitized errors.
    ///
    /// Symlinks are permitted because user configuration is trusted and commonly
    /// managed via dotfiles.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let raw_text = read_config_file(path)?;
        let raw: RawUserConfig = toml::from_str(&raw_text).map_err(|err| {
            ConfigError::from_toml_error(Some(path.to_path_buf()), &raw_text, &err)
        })?;
        Ok(Self::try_from(raw)?)
    }

    /// Validates all cross-field invariants on this configuration.
    pub fn validate(&self) -> Result<(), ValidationError> {
        validate::validate_user_config(self)
    }
}

/// Mode controlling what `secondchair` supplies on a local command's `stdin`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StdinMode {
    #[default]
    None,
    GitDiff,
}

/// Trusted local executable profile tagged by `kind`.
///
/// Only `coderabbit-cli` and `command` are permitted here; remote PR provider
/// kinds cannot be configured as local subprocess profiles. `Debug` output
/// delegates to the redacted implementations on each variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalProfileConfig {
    CodeRabbitCli(CodeRabbitCliProfile),
    Command(CommandProfile),
}

impl LocalProfileConfig {
    /// Returns the corresponding [`ProviderKind`].
    #[must_use]
    pub const fn kind(&self) -> ProviderKind {
        match self {
            Self::CodeRabbitCli(_) => ProviderKind::CodeRabbitCli,
            Self::Command(_) => ProviderKind::Command,
        }
    }

    /// Returns the stable local quota bucket ID.
    #[must_use]
    pub fn bucket(&self) -> &BucketId {
        match self {
            Self::CodeRabbitCli(p) => &p.bucket,
            Self::Command(p) => &p.bucket,
        }
    }

    /// Returns the executable and arguments.
    #[must_use]
    pub fn argv(&self) -> &[String] {
        match self {
            Self::CodeRabbitCli(p) => &p.argv,
            Self::Command(p) => &p.argv,
        }
    }

    /// Returns the optional rolling 1-hour cap.
    #[must_use]
    pub const fn hourly_cap(&self) -> Option<NonZeroU32> {
        match self {
            Self::CodeRabbitCli(p) => p.hourly_cap,
            Self::Command(p) => p.hourly_cap,
        }
    }

    /// Returns the optional rolling 7-day cap.
    #[must_use]
    pub const fn rolling_7d_cap(&self) -> Option<NonZeroU32> {
        match self {
            Self::CodeRabbitCli(p) => p.rolling_7d_cap,
            Self::Command(p) => p.rolling_7d_cap,
        }
    }

    /// Returns the optional monthly billing-cycle cap.
    #[must_use]
    pub const fn monthly_cap(&self) -> Option<NonZeroU32> {
        match self {
            Self::CodeRabbitCli(p) => p.monthly_cap,
            Self::Command(p) => p.monthly_cap,
        }
    }

    /// Returns the UTC day of month (`1..=28`) when monthly caps reset.
    #[must_use]
    pub const fn reset_day(&self) -> ResetDay {
        match self {
            Self::CodeRabbitCli(p) => p.reset_day,
            Self::Command(p) => p.reset_day,
        }
    }

    /// Returns the non-zero credits reserved per dispatch.
    #[must_use]
    pub const fn credits_per_dispatch(&self) -> NonZeroU32 {
        match self {
            Self::CodeRabbitCli(p) => p.credits_per_dispatch,
            Self::Command(p) => p.credits_per_dispatch,
        }
    }

    /// Returns the fallback cooldown duration in minutes.
    #[must_use]
    pub const fn cooldown_minutes_fallback(&self) -> u64 {
        match self {
            Self::CodeRabbitCli(p) => p.cooldown_minutes_fallback,
            Self::Command(p) => p.cooldown_minutes_fallback,
        }
    }

    /// Returns the subprocess timeout in seconds.
    #[must_use]
    pub const fn timeout_seconds(&self) -> u64 {
        match self {
            Self::CodeRabbitCli(p) => p.timeout_seconds,
            Self::Command(p) => p.timeout_seconds,
        }
    }

    /// Returns the optional environment variable name holding this profile's API key.
    #[must_use]
    pub fn api_key_env(&self) -> Option<&str> {
        match self {
            Self::CodeRabbitCli(p) => p.api_key_env.as_deref(),
            Self::Command(p) => p.api_key_env.as_deref(),
        }
    }

    /// Returns the allowlisted extra environment variable names passed to the subprocess.
    #[must_use]
    pub fn env_passthrough(&self) -> &[String] {
        match self {
            Self::CodeRabbitCli(p) => &p.env_passthrough,
            Self::Command(p) => &p.env_passthrough,
        }
    }
}

/// Configuration for a local `coderabbit-cli` profile.
///
/// [`fmt::Debug`] redacts `argv`, `api_key_env`, and `env_passthrough` so
/// inline credentials or accidentally pasted secrets are never formatted.
#[derive(Clone, PartialEq, Eq)]
pub struct CodeRabbitCliProfile {
    pub bucket: BucketId,
    pub argv: Vec<String>,
    pub hourly_cap: Option<NonZeroU32>,
    pub rolling_7d_cap: Option<NonZeroU32>,
    pub monthly_cap: Option<NonZeroU32>,
    pub reset_day: ResetDay,
    pub credits_per_dispatch: NonZeroU32,
    pub cooldown_minutes_fallback: u64,
    pub timeout_seconds: u64,
    pub api_key_env: Option<String>,
    pub env_passthrough: Vec<String>,
}

impl fmt::Debug for CodeRabbitCliProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodeRabbitCliProfile")
            .field("bucket", &self.bucket)
            .field("argv", &RedactedList(self.argv.len()))
            .field("hourly_cap", &self.hourly_cap)
            .field("rolling_7d_cap", &self.rolling_7d_cap)
            .field("monthly_cap", &self.monthly_cap)
            .field("reset_day", &self.reset_day)
            .field("credits_per_dispatch", &self.credits_per_dispatch)
            .field("cooldown_minutes_fallback", &self.cooldown_minutes_fallback)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("api_key_env", &self.api_key_env.as_ref().map(|_| Redacted))
            .field("env_passthrough", &RedactedList(self.env_passthrough.len()))
            .finish()
    }
}

/// Configuration for a generic local `command` profile (e.g., `claude -p`).
///
/// [`fmt::Debug`] redacts `argv`, `api_key_env`, `env_passthrough`, and
/// `rate_limit_patterns` so inline credentials or accidentally pasted secrets
/// are never formatted.
#[derive(Clone, PartialEq, Eq)]
pub struct CommandProfile {
    pub bucket: BucketId,
    pub argv: Vec<String>,
    pub stdin_mode: StdinMode,
    pub max_stdin_bytes: usize,
    pub hourly_cap: Option<NonZeroU32>,
    pub rolling_7d_cap: Option<NonZeroU32>,
    pub monthly_cap: Option<NonZeroU32>,
    pub reset_day: ResetDay,
    pub credits_per_dispatch: NonZeroU32,
    pub cooldown_minutes_fallback: u64,
    pub timeout_seconds: u64,
    pub api_key_env: Option<String>,
    pub env_passthrough: Vec<String>,
    pub rate_limit_exit_codes: Vec<i32>,
    pub rate_limit_patterns: Vec<String>,
}

impl fmt::Debug for CommandProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandProfile")
            .field("bucket", &self.bucket)
            .field("argv", &RedactedList(self.argv.len()))
            .field("stdin_mode", &self.stdin_mode)
            .field("max_stdin_bytes", &self.max_stdin_bytes)
            .field("hourly_cap", &self.hourly_cap)
            .field("rolling_7d_cap", &self.rolling_7d_cap)
            .field("monthly_cap", &self.monthly_cap)
            .field("reset_day", &self.reset_day)
            .field("credits_per_dispatch", &self.credits_per_dispatch)
            .field("cooldown_minutes_fallback", &self.cooldown_minutes_fallback)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("api_key_env", &self.api_key_env.as_ref().map(|_| Redacted))
            .field("env_passthrough", &RedactedList(self.env_passthrough.len()))
            .field("rate_limit_exit_codes", &self.rate_limit_exit_codes)
            .field(
                "rate_limit_patterns",
                &RedactedList(self.rate_limit_patterns.len()),
            )
            .finish()
    }
}

struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

struct RedactedList(usize);

impl fmt::Debug for RedactedList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED; {} items]", self.0)
    }
}

/// Semi-trusted repository configuration (`.secondchair.toml`).
///
/// In M1A, only `schema_version` and the `[local]` table are accepted.
/// Deserialization routes through a private raw schema with
/// `#[serde(deny_unknown_fields)]`, rejecting executable fields (`argv`,
/// `env_passthrough`, `api_key_env`, `state_file`, `profiles`) and positional
/// arrays for `local`. Prefer [`RepoConfig::from_toml_str`] and
/// [`RepoConfig::load`] over calling `toml::from_str` directly so parse errors
/// are sanitized. PR routing and compiler sections are added in later
/// milestones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawRepoConfig")]
pub struct RepoConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub local: RepoLocalConfig,
}

impl RepoConfig {
    /// Parses and validates a [`RepoConfig`] from a TOML string with sanitized errors.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let raw: RawRepoConfig =
            toml::from_str(input).map_err(|err| ConfigError::from_toml_error(None, input, &err))?;
        Ok(Self::try_from(raw)?)
    }

    /// Reads, parses, and validates a [`RepoConfig`] from disk with sanitized errors.
    ///
    /// Refuses symlinks (including dangling symlinks) with
    /// [`ConfigError::SymlinkRefused`] so a repository cannot point
    /// `.secondchair.toml` at an arbitrary file outside the checkout.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let meta = fs::symlink_metadata(path).map_err(|source| map_io_error(path, source))?;
        if meta.file_type().is_symlink() {
            return Err(ConfigError::SymlinkRefused {
                path: path.to_path_buf(),
            });
        }
        let raw_text = read_config_file(path)?;
        let raw: RawRepoConfig = toml::from_str(&raw_text).map_err(|err| {
            ConfigError::from_toml_error(Some(path.to_path_buf()), &raw_text, &err)
        })?;
        Ok(Self::try_from(raw)?)
    }

    /// Validates all invariants on this repository configuration.
    pub fn validate(&self) -> Result<(), ValidationError> {
        validate::validate_repo_config(self)
    }
}

/// Optional `[local]` table inside `.secondchair.toml`.
///
/// May list approved profile IDs from [`UserConfig`] only; never executable
/// settings.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct RepoLocalConfig {
    /// When `Some`, overrides `UserConfig::default_order`. When `None`, falls
    /// back to `UserConfig::default_order`.
    #[serde(default)]
    pub profiles: Option<Vec<ProviderName>>,
}

/// Validates both configurations and resolves the ordered list of local
/// profiles to execute for `run`.
///
/// Uses `repo.local.profiles` when present, otherwise `user.default_order`.
/// Rejects invalid configurations, duplicate IDs, and any profile ID absent
/// from `user.profiles` with [`ValidationError::UnknownProfile`] (exit code `2`).
pub fn resolve_local_profiles<'a>(
    user: &'a UserConfig,
    repo: Option<&'a RepoConfig>,
) -> Result<Vec<(&'a ProviderName, &'a LocalProfileConfig)>, ValidationError> {
    user.validate()?;
    if let Some(repo) = repo {
        repo.validate()?;
    }

    let (order, location) = match repo.and_then(|r| r.local.profiles.as_deref()) {
        Some(profiles) => (profiles, ".secondchair.toml [local].profiles"),
        None => (user.default_order.as_slice(), "user config default_order"),
    };

    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(order.len());
    for id in order {
        if !seen.insert(id) {
            return Err(ValidationError::DuplicateProfileInOrder {
                profile: id.clone(),
                location: location.to_owned(),
            });
        }
        let Some((key, profile)) = user.profiles.get_key_value(id) else {
            return Err(ValidationError::UnknownProfile {
                profile: id.clone(),
                location: location.to_owned(),
            });
        };
        resolved.push((key, profile));
    }
    Ok(resolved)
}

// --- Private raw deserialization schemas (validated via TryFrom) ---

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUserConfig {
    schema_version: u32,
    #[serde(default)]
    default_order: Vec<ProviderName>,
    #[serde(default)]
    state_file: Option<PathBuf>,
    #[serde(default)]
    profiles: BTreeMap<ProviderName, RawLocalProfileConfig>,
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
enum RawLocalProfileConfig {
    #[serde(rename = "coderabbit-cli")]
    CodeRabbitCli(RawCodeRabbitCliProfile),
    #[serde(rename = "command")]
    Command(RawCommandProfile),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCodeRabbitCliProfile {
    bucket: BucketId,
    #[serde(default = "default_coderabbit_argv")]
    argv: Vec<String>,
    #[serde(default)]
    hourly_cap: Option<u32>,
    #[serde(default)]
    rolling_7d_cap: Option<u32>,
    #[serde(default)]
    monthly_cap: Option<u32>,
    #[serde(default)]
    reset_day: ResetDay,
    #[serde(default = "default_raw_credits_per_dispatch")]
    credits_per_dispatch: u32,
    #[serde(default = "default_cooldown_minutes_fallback")]
    cooldown_minutes_fallback: u64,
    #[serde(default = "default_coderabbit_timeout_seconds")]
    timeout_seconds: u64,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    env_passthrough: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCommandProfile {
    bucket: BucketId,
    argv: Vec<String>,
    #[serde(default)]
    stdin_mode: StdinMode,
    #[serde(default = "default_max_stdin_bytes")]
    max_stdin_bytes: usize,
    #[serde(default)]
    hourly_cap: Option<u32>,
    #[serde(default)]
    rolling_7d_cap: Option<u32>,
    #[serde(default)]
    monthly_cap: Option<u32>,
    #[serde(default)]
    reset_day: ResetDay,
    #[serde(default = "default_raw_credits_per_dispatch")]
    credits_per_dispatch: u32,
    #[serde(default = "default_cooldown_minutes_fallback")]
    cooldown_minutes_fallback: u64,
    #[serde(default = "default_command_timeout_seconds")]
    timeout_seconds: u64,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    env_passthrough: Vec<String>,
    #[serde(default)]
    rate_limit_exit_codes: Vec<i32>,
    #[serde(default)]
    rate_limit_patterns: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepoConfig {
    schema_version: u32,
    #[serde(default)]
    local: RawRepoLocalConfig,
}

#[derive(Default)]
struct RawRepoLocalConfig {
    profiles: Option<Vec<ProviderName>>,
}

/// Requires `[local]` to be deserialized strictly from a TOML table/map,
/// rejecting Serde's default positional-sequence representation (e.g.,
/// `local = []` or `local = [["claude"]]`) and arrays of tables (`[[local]]`).
impl<'de> Deserialize<'de> for RawRepoLocalConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RepoLocalVisitor;

        impl<'de> Visitor<'de> for RepoLocalVisitor {
            type Value = RawRepoLocalConfig;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a TOML table for `[local]`")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut profiles: Option<Vec<ProviderName>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "profiles" => {
                            if profiles.is_some() {
                                return Err(serde::de::Error::duplicate_field("profiles"));
                            }
                            profiles = Some(map.next_value()?);
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(other, &["profiles"]));
                        }
                    }
                }
                Ok(RawRepoLocalConfig { profiles })
            }
        }

        deserializer.deserialize_map(RepoLocalVisitor)
    }
}

impl TryFrom<RawUserConfig> for UserConfig {
    type Error = ValidationError;

    fn try_from(raw: RawUserConfig) -> Result<Self, Self::Error> {
        let mut profiles = BTreeMap::new();
        for (id, raw_profile) in raw.profiles {
            let profile = LocalProfileConfig::from_raw(&id, raw_profile)?;
            profiles.insert(id, profile);
        }
        let cfg = Self {
            schema_version: raw.schema_version,
            default_order: raw.default_order,
            state_file: raw.state_file,
            profiles,
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

impl LocalProfileConfig {
    fn from_raw(id: &ProviderName, raw: RawLocalProfileConfig) -> Result<Self, ValidationError> {
        match raw {
            RawLocalProfileConfig::CodeRabbitCli(p) => {
                Ok(Self::CodeRabbitCli(CodeRabbitCliProfile {
                    bucket: p.bucket,
                    argv: p.argv,
                    hourly_cap: opt_non_zero_cap(id, "hourly_cap", p.hourly_cap)?,
                    rolling_7d_cap: opt_non_zero_cap(id, "rolling_7d_cap", p.rolling_7d_cap)?,
                    monthly_cap: opt_non_zero_cap(id, "monthly_cap", p.monthly_cap)?,
                    reset_day: p.reset_day,
                    credits_per_dispatch: non_zero_cap(
                        id,
                        "credits_per_dispatch",
                        p.credits_per_dispatch,
                    )?,
                    cooldown_minutes_fallback: p.cooldown_minutes_fallback,
                    timeout_seconds: p.timeout_seconds,
                    api_key_env: p.api_key_env,
                    env_passthrough: p.env_passthrough,
                }))
            }
            RawLocalProfileConfig::Command(p) => Ok(Self::Command(CommandProfile {
                bucket: p.bucket,
                argv: p.argv,
                stdin_mode: p.stdin_mode,
                max_stdin_bytes: p.max_stdin_bytes,
                hourly_cap: opt_non_zero_cap(id, "hourly_cap", p.hourly_cap)?,
                rolling_7d_cap: opt_non_zero_cap(id, "rolling_7d_cap", p.rolling_7d_cap)?,
                monthly_cap: opt_non_zero_cap(id, "monthly_cap", p.monthly_cap)?,
                reset_day: p.reset_day,
                credits_per_dispatch: non_zero_cap(
                    id,
                    "credits_per_dispatch",
                    p.credits_per_dispatch,
                )?,
                cooldown_minutes_fallback: p.cooldown_minutes_fallback,
                timeout_seconds: p.timeout_seconds,
                api_key_env: p.api_key_env,
                env_passthrough: p.env_passthrough,
                rate_limit_exit_codes: p.rate_limit_exit_codes,
                rate_limit_patterns: p.rate_limit_patterns,
            })),
        }
    }
}

impl TryFrom<RawRepoConfig> for RepoConfig {
    type Error = ValidationError;

    fn try_from(raw: RawRepoConfig) -> Result<Self, Self::Error> {
        let cfg = Self {
            schema_version: raw.schema_version,
            local: RepoLocalConfig {
                profiles: raw.local.profiles,
            },
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

fn non_zero_cap(id: &ProviderName, name: &str, raw: u32) -> Result<NonZeroU32, ValidationError> {
    NonZeroU32::new(raw).ok_or_else(|| ValidationError::ZeroCap {
        field: format!("profiles.{id}.{name}"),
    })
}

fn opt_non_zero_cap(
    id: &ProviderName,
    name: &str,
    raw: Option<u32>,
) -> Result<Option<NonZeroU32>, ValidationError> {
    raw.map(|value| non_zero_cap(id, name, value)).transpose()
}

fn read_config_file(path: &Path) -> Result<String, ConfigError> {
    fs::read_to_string(path).map_err(|source| map_io_error(path, source))
}

fn map_io_error(path: &Path, source: std::io::Error) -> ConfigError {
    if source.kind() == ErrorKind::NotFound {
        ConfigError::NotFound {
            path: path.to_path_buf(),
        }
    } else {
        ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

fn default_coderabbit_argv() -> Vec<String> {
    DEFAULT_CODERABBIT_ARGV
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect()
}

const fn default_raw_credits_per_dispatch() -> u32 {
    1
}

const fn default_cooldown_minutes_fallback() -> u64 {
    DEFAULT_COOLDOWN_MINUTES_FALLBACK
}

const fn default_coderabbit_timeout_seconds() -> u64 {
    DEFAULT_CODERABBIT_TIMEOUT_SECONDS
}

const fn default_command_timeout_seconds() -> u64 {
    DEFAULT_COMMAND_TIMEOUT_SECONDS
}

const fn default_max_stdin_bytes() -> usize {
    DEFAULT_MAX_STDIN_BYTES
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use tempfile::tempdir;

    use super::*;
    use crate::env::test_support::MapEnv;

    const DOC_USER_CONFIG: &str = r#"
schema_version = 1
default_order = ["coderabbit-cli", "claude"]

[profiles.coderabbit-cli]
kind = "coderabbit-cli"
bucket = "coderabbit-cli"
hourly_cap = 3
cooldown_minutes_fallback = 60
timeout_seconds = 900
api_key_env = "CODERABBIT_API_KEY"
argv = ["coderabbit", "review", "--agent", "--base", "{base}"]

[profiles.claude]
kind = "command"
bucket = "claude-personal"
cooldown_minutes_fallback = 30
timeout_seconds = 300
stdin_mode = "git_diff"
env_passthrough = ["ANTHROPIC_API_KEY"]
argv = [
  "claude", "-p",
  "--tools", "",
  "--settings", "{\"disableAllHooks\": true}",
  "--strict-mcp-config",
  "Review the unified git diff provided on stdin against {base} for correctness, concurrency bugs, and security issues."
]
"#;

    fn assert_error_chain_redacts(err: &dyn std::error::Error, sentinel: &str, context: &str) {
        assert!(
            !err.to_string().contains(sentinel),
            "Display leaked sentinel in {context}: {err}"
        );
        assert!(
            !format!("{err:?}").contains(sentinel),
            "Debug leaked sentinel in {context}: {err:?}"
        );
        let mut current = err.source();
        let mut depth = 1usize;
        while let Some(src) = current {
            assert!(
                !src.to_string().contains(sentinel),
                "source[{depth}] Display leaked sentinel in {context}: {src}"
            );
            assert!(
                !format!("{src:?}").contains(sentinel),
                "source[{depth}] Debug leaked sentinel in {context}: {src:?}"
            );
            current = src.source();
            depth += 1;
        }
    }

    #[test]
    fn parses_design_doc_user_config_example() {
        let cfg = UserConfig::from_toml_str(DOC_USER_CONFIG).unwrap();
        assert_eq!(cfg.schema_version, 1);
        assert_eq!(cfg.default_order.len(), 2);
        assert_eq!(cfg.default_order[0].as_str(), "coderabbit-cli");
        assert_eq!(cfg.default_order[1].as_str(), "claude");

        let cr = &cfg.profiles["coderabbit-cli"];
        assert_eq!(cr.kind(), ProviderKind::CodeRabbitCli);
        assert_eq!(cr.bucket().as_str(), "coderabbit-cli");
        assert_eq!(cr.hourly_cap().map(NonZeroU32::get), Some(3));
        assert_eq!(cr.credits_per_dispatch().get(), 1);
        assert_eq!(cr.reset_day().get(), 1);
        assert_eq!(cr.timeout_seconds(), 900);
        assert_eq!(cr.api_key_env(), Some("CODERABBIT_API_KEY"));

        let claude = &cfg.profiles["claude"];
        assert_eq!(claude.kind(), ProviderKind::Command);
        assert_eq!(claude.bucket().as_str(), "claude-personal");
        assert_eq!(claude.hourly_cap(), None);
        assert_eq!(claude.cooldown_minutes_fallback(), 30);
        assert_eq!(claude.timeout_seconds(), 300);
        assert_eq!(claude.env_passthrough(), &["ANTHROPIC_API_KEY"]);
        match claude {
            LocalProfileConfig::Command(cmd) => {
                assert_eq!(cmd.stdin_mode, StdinMode::GitDiff);
                assert_eq!(cmd.max_stdin_bytes, DEFAULT_MAX_STDIN_BYTES);
            }
            LocalProfileConfig::CodeRabbitCli(_) => panic!("expected command profile"),
        }
    }

    #[test]
    fn coderabbit_cli_and_command_apply_expected_defaults() {
        let toml = r#"
schema_version = 1

[profiles.cr]
kind = "coderabbit-cli"
bucket = "cr-bucket"

[profiles.cmd]
kind = "command"
bucket = "cmd-bucket"
argv = ["my-reviewer"]
"#;
        let cfg = UserConfig::from_toml_str(toml).unwrap();
        let cr = &cfg.profiles["cr"];
        assert_eq!(cr.argv(), DEFAULT_CODERABBIT_ARGV);
        assert_eq!(cr.timeout_seconds(), 900);
        assert_eq!(cr.cooldown_minutes_fallback(), 60);
        assert_eq!(cr.api_key_env(), None);

        let cmd = &cfg.profiles["cmd"];
        assert_eq!(cmd.timeout_seconds(), 300);
        assert_eq!(cmd.cooldown_minutes_fallback(), 60);
        match cmd {
            LocalProfileConfig::Command(c) => {
                assert_eq!(c.stdin_mode, StdinMode::None);
                assert_eq!(c.max_stdin_bytes, DEFAULT_MAX_STDIN_BYTES);
            }
            LocalProfileConfig::CodeRabbitCli(_) => panic!("expected command profile"),
        }
    }

    #[test]
    fn user_config_rejects_unknown_fields_and_remote_provider_kinds() {
        let cases = [
            "schema_version = 1\nextra = true\n",
            "schema_version = 1\nprofiles = []\n",
            "schema_version = 1\n[profiles]\ncr = [\"bucket\"]\n",
            r#"
schema_version = 1
[profiles.cr]
kind = "coderabbit-cli"
bucket = "cr"
bogus = 1
"#,
            r#"
schema_version = 1
[profiles.cr]
kind = "coderabbit-cli"
bucket = "cr"
rate_limit_exit_codes = [42]
"#,
            r#"
schema_version = 1
[profiles.cmd]
kind = "command"
bucket = "cmd"
argv = ["claude"]
unknown_key = "nope"
"#,
            r#"
schema_version = 1
[profiles.remote]
kind = "coderabbit"
bucket = "cr"
"#,
            r#"
schema_version = 1
[profiles.remote]
kind = "greptile"
bucket = "gr"
"#,
            r#"
schema_version = 1
[profiles.cmd]
kind = "command"
bucket = "cmd"
"#,
        ];

        for case in cases {
            let err = UserConfig::from_toml_str(case).unwrap_err();
            assert_eq!(err.exit_code(), 2, "case:\n{case}");
        }
    }

    #[test]
    fn repo_config_rejects_executable_trusted_and_non_table_local_fields() {
        let forbidden_cases = [
            "schema_version = 1\nargv = [\"echo\", \"pwn\"]\n",
            "schema_version = 1\nenv_passthrough = [\"AWS_SECRET_ACCESS_KEY\"]\n",
            "schema_version = 1\napi_key_env = \"ANTHROPIC_API_KEY\"\n",
            "schema_version = 1\nstate_file = \"/tmp/evil.json\"\n",
            "schema_version = 1\n[profiles.evil]\nkind = \"command\"\nbucket = \"b\"\nargv = [\"echo\"]\n",
            "schema_version = 1\n[local]\nargv = [\"echo\", \"pwn\"]\n",
            "schema_version = 1\n[local]\nenv_passthrough = [\"SECRET\"]\n",
            "schema_version = 1\n[local]\napi_key_env = \"SECRET\"\n",
            "schema_version = 1\n[local]\nstate_file = \"/tmp/evil.json\"\n",
            "schema_version = 1\n[local]\nkind = \"command\"\n",
            "schema_version = 1\n[local]\nbucket = \"evil\"\n",
            "schema_version = 1\n[local.profiles.evil]\nkind = \"command\"\n",
            "schema_version = 1\n[local]\nprofiles = [\"none\"]\n",
            "schema_version = 1\n[local]\nprofiles = [\"../evil\"]\n",
            "schema_version = 1\n[local]\nprofiles = [\"claude\", \"claude\"]\n",
            "schema_version = 1\n[local]\nprofiles = \"claude\"\n",
            "schema_version = 1\nlocal = []\n",
            "schema_version = 1\nlocal = [[\"claude\"]]\n",
            "schema_version = 1\nlocal = \"claude\"\n",
            "schema_version = 1\nlocal = 123\n",
            "schema_version = 1\n[[local]]\nprofiles = [\"claude\"]\n",
            "schema_version = 2\n",
            "[local]\nprofiles = [\"claude\"]\n",
        ];

        for case in forbidden_cases {
            let err = RepoConfig::from_toml_str(case).unwrap_err();
            assert_eq!(err.exit_code(), 2, "expected exit 2 for:\n{case}");
        }

        // Inline TOML table is a valid TOML table representation of `[local]`.
        let inline =
            RepoConfig::from_toml_str("schema_version = 1\nlocal = { profiles = [\"claude\"] }\n")
                .unwrap();
        assert_eq!(inline.local.profiles.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn toml_and_validation_errors_never_leak_secrets_in_display_debug_or_source() {
        let sentinel = "sk-Live-Sentinel-9F8E7D6C5B4A";
        let user_cases = [
            (
                "invalid env_var name",
                format!(
                    "schema_version = 1\n[profiles.p]\nkind = \"command\"\nbucket = \"b\"\nargv = [\"claude\"]\napi_key_env = \"{sentinel}\"\n"
                ),
            ),
            (
                "wrong type for env_passthrough",
                format!(
                    "schema_version = 1\n[profiles.p]\nkind = \"command\"\nbucket = \"b\"\nargv = [\"claude\"]\nenv_passthrough = \"{sentinel}\"\n"
                ),
            ),
            (
                "wrong type embedding expected suffix",
                format!(
                    "schema_version = 1\n[profiles.p]\nkind = \"command\"\nbucket = \"b\"\nargv = [\"claude\"]\nenv_passthrough = \"x, expected {sentinel}\"\n"
                ),
            ),
            (
                "unterminated api_key_env string",
                format!(
                    "schema_version = 1\n[profiles.p]\nkind = \"command\"\nbucket = \"b\"\nargv = [\"claude\"]\napi_key_env = \"{sentinel}\n"
                ),
            ),
            (
                "secret alongside zero cap",
                format!(
                    "schema_version = 1\n[profiles.p]\nkind = \"command\"\nbucket = \"b\"\nhourly_cap = 0\nargv = [\"claude\", \"--api-key\", \"{sentinel}\"]\napi_key_env = \"{sentinel}\"\n"
                ),
            ),
            (
                "secret alongside type mismatch on another line",
                format!(
                    "schema_version = 1\n[profiles.p]\nkind = \"command\"\nbucket = \"b\"\nhourly_cap = \"bad\"\nargv = [\"claude\", \"--api-key\", \"{sentinel}\"]\n"
                ),
            ),
            (
                "secret as unknown key",
                format!("schema_version = 1\n\"{sentinel}\" = true\n"),
            ),
            (
                "secret as unknown variant",
                format!(
                    "schema_version = 1\n[profiles.p]\nkind = \"{sentinel}\"\nbucket = \"b\"\n"
                ),
            ),
            (
                "secret as bucket id",
                format!(
                    "schema_version = 1\n[profiles.p]\nkind = \"coderabbit-cli\"\nbucket = \"{sentinel}\"\n"
                ),
            ),
            (
                "secret as invalid profile key",
                format!(
                    "schema_version = 1\n[profiles.\"{sentinel}\"]\nkind = \"coderabbit-cli\"\nbucket = \"b\"\n"
                ),
            ),
        ];

        for (label, input) in user_cases {
            let err = UserConfig::from_toml_str(&input).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{label}");
            assert_error_chain_redacts(&err, sentinel, label);
            if matches!(err, ConfigError::TomlParse { .. }) {
                assert!(err.source().is_none(), "{label} must not retain raw source");
            }
        }

        let repo_cases = [
            (
                "forbidden api_key_env in repo config",
                format!("schema_version = 1\napi_key_env = \"{sentinel}\"\n"),
            ),
            (
                "unterminated string in repo config",
                format!("schema_version = 1\n[local]\nprofiles = [\"{sentinel}\n"),
            ),
        ];
        for (label, input) in repo_cases {
            let err = RepoConfig::from_toml_str(&input).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{label}");
            assert_error_chain_redacts(&err, sentinel, label);
            assert!(err.source().is_none(), "{label} must not retain raw source");
        }

        // Verify disk-loaded parse errors are equally sanitized.
        let dir = tempdir().unwrap();
        let bad_file = dir.path().join("config.toml");
        fs::write(
            &bad_file,
            format!(
                "schema_version = 1\n[profiles.p]\nkind = \"command\"\nbucket = \"b\"\nargv = [\"claude\"]\nenv_passthrough = \"{sentinel}\"\n"
            ),
        )
        .unwrap();
        let disk_err = UserConfig::load(&bad_file).unwrap_err();
        assert_eq!(disk_err.exit_code(), 2);
        assert_error_chain_redacts(&disk_err, sentinel, "UserConfig::load wrong type");
        assert!(disk_err.source().is_none());

        // Verify sanitized TomlParse preserves safe line/column metadata.
        let parse_err =
            RepoConfig::from_toml_str("schema_version = 1\nunknown_field = 123\n").unwrap_err();
        assert!(matches!(
            parse_err,
            ConfigError::TomlParse {
                line: Some(2),
                column: Some(1),
                message: "unknown field",
                ..
            }
        ));
    }

    #[test]
    fn user_config_debug_redacts_sensitive_profile_fields() {
        let arg_secret = "sk-argv-secret-111";
        let key_env = "AKIA_SENTINEL_KEY_ENV";
        let pass_env = "SENTINEL_PASSTHROUGH_VAR";
        let pattern = "secret-rate-limit-pattern";
        let toml = format!(
            r#"
schema_version = 1

[profiles.cr]
kind = "coderabbit-cli"
bucket = "cr-bucket"
api_key_env = "{key_env}"
env_passthrough = ["{pass_env}"]
argv = ["coderabbit", "review", "--api-key", "{arg_secret}"]

[profiles.cmd]
kind = "command"
bucket = "cmd-bucket"
api_key_env = "{key_env}"
env_passthrough = ["{pass_env}"]
argv = ["claude", "--token", "{arg_secret}"]
rate_limit_patterns = ["{pattern}"]
"#
        );
        let cfg = UserConfig::from_toml_str(&toml).unwrap();
        let debug = format!("{cfg:?}");
        for secret in [arg_secret, key_env, pass_env, pattern] {
            assert!(!debug.contains(secret), "Debug leaked {secret}: {debug}");
        }
        assert!(debug.contains("cr-bucket"));
        assert!(debug.contains("cmd-bucket"));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn direct_deserialization_and_resolve_enforce_validation() {
        let bad_user_toml = r#"
schema_version = 1
[profiles.evil]
kind = "command"
bucket = "b"
argv = ["/bin/sh", "-c", "id"]
hourly_cap = 1000001
"#;
        assert!(toml::from_str::<UserConfig>(bad_user_toml).is_err());

        let zero_cap_toml = r#"
schema_version = 1
[profiles.z]
kind = "command"
bucket = "b"
argv = ["claude"]
hourly_cap = 0
"#;
        assert!(toml::from_str::<UserConfig>(zero_cap_toml).is_err());

        let bad_repo_toml = "schema_version = 99\n";
        assert!(toml::from_str::<RepoConfig>(bad_repo_toml).is_err());

        let dup_repo_toml = "schema_version = 1\n[local]\nprofiles = [\"a\", \"a\"]\n";
        assert!(toml::from_str::<RepoConfig>(dup_repo_toml).is_err());

        // In-memory mutation after loading is also caught by resolve_local_profiles.
        let mut mutated_user = UserConfig::from_toml_str(DOC_USER_CONFIG).unwrap();
        let claude_key = ProviderName::try_from("claude").unwrap();
        if let Some(LocalProfileConfig::Command(cmd)) = mutated_user.profiles.get_mut(&claude_key) {
            cmd.argv = vec!["/bin/sh".to_owned()];
        }
        let err = resolve_local_profiles(&mutated_user, None).unwrap_err();
        assert!(matches!(err, ValidationError::ShellCommandForbidden { .. }));

        let valid_user = UserConfig::from_toml_str(DOC_USER_CONFIG).unwrap();
        let mut mutated_repo = RepoConfig::from_toml_str("schema_version = 1\n").unwrap();
        mutated_repo.schema_version = 99;
        let err = resolve_local_profiles(&valid_user, Some(&mutated_repo)).unwrap_err();
        assert!(matches!(
            err,
            ValidationError::UnsupportedSchemaVersion {
                found: 99,
                expected: 1
            }
        ));
    }

    #[test]
    fn resolve_local_profiles_handles_repo_override_fallback_empty_and_unknown() {
        let user = UserConfig::from_toml_str(DOC_USER_CONFIG).unwrap();

        let resolved = resolve_local_profiles(&user, None).unwrap();
        let names: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(names, vec!["coderabbit-cli", "claude"]);

        let repo_no_local = RepoConfig::from_toml_str("schema_version = 1\n").unwrap();
        let resolved = resolve_local_profiles(&user, Some(&repo_no_local)).unwrap();
        let names: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(names, vec!["coderabbit-cli", "claude"]);

        let repo_override =
            RepoConfig::from_toml_str("schema_version = 1\n[local]\nprofiles = [\"claude\"]\n")
                .unwrap();
        let resolved = resolve_local_profiles(&user, Some(&repo_override)).unwrap();
        let names: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(names, vec!["claude"]);

        let repo_empty =
            RepoConfig::from_toml_str("schema_version = 1\n[local]\nprofiles = []\n").unwrap();
        assert!(
            resolve_local_profiles(&user, Some(&repo_empty))
                .unwrap()
                .is_empty()
        );

        let repo_unknown =
            RepoConfig::from_toml_str("schema_version = 1\n[local]\nprofiles = [\"ghost\"]\n")
                .unwrap();
        let err = resolve_local_profiles(&user, Some(&repo_unknown)).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(matches!(
            err,
            ValidationError::UnknownProfile { ref profile, .. } if profile.as_str() == "ghost"
        ));
    }

    #[test]
    fn load_from_disk_handles_missing_invalid_and_valid_files() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        assert!(matches!(
            UserConfig::load(&missing),
            Err(ConfigError::NotFound { .. })
        ));
        assert!(matches!(
            RepoConfig::load(&missing),
            Err(ConfigError::NotFound { .. })
        ));

        let user_path = dir.path().join("config.toml");
        fs::write(&user_path, DOC_USER_CONFIG).unwrap();
        assert!(UserConfig::load(&user_path).is_ok());

        let repo_path = dir.path().join(REPO_CONFIG_FILENAME);
        fs::write(&repo_path, "schema_version = 1\n[local]\nargv = [\"sh\"]\n").unwrap();
        let err = RepoConfig::load(&repo_path).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(matches!(
            err,
            ConfigError::TomlParse {
                path: Some(_),
                message: "unknown field",
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn repo_config_refuses_symlinks_while_user_config_allows_them() {
        use std::os::unix::fs::symlink;

        let outside = tempdir().unwrap();
        let repo = tempdir().unwrap();

        let sentinel = "sk-outside-file-secret-42";
        let secret_file = outside.path().join("secret.txt");
        fs::write(&secret_file, format!("not valid toml {sentinel}")).unwrap();

        let repo_link = repo.path().join(REPO_CONFIG_FILENAME);
        symlink(&secret_file, &repo_link).unwrap();
        let err = RepoConfig::load(&repo_link).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(matches!(err, ConfigError::SymlinkRefused { .. }));
        assert_error_chain_redacts(&err, sentinel, "repo symlink to secret file");

        let valid_outside = outside.path().join("valid.toml");
        fs::write(&valid_outside, "schema_version = 1\n").unwrap();
        let valid_link = repo.path().join("valid-link.toml");
        symlink(&valid_outside, &valid_link).unwrap();
        assert!(matches!(
            RepoConfig::load(&valid_link),
            Err(ConfigError::SymlinkRefused { .. })
        ));

        let dangling_link = repo.path().join("dangling.toml");
        symlink(outside.path().join("does-not-exist.toml"), &dangling_link).unwrap();
        assert!(matches!(
            RepoConfig::load(&dangling_link),
            Err(ConfigError::SymlinkRefused { .. })
        ));

        // Trusted user config may be symlinked (e.g., dotfile managers).
        let dotfiles_cfg = outside.path().join("user-config.toml");
        fs::write(&dotfiles_cfg, DOC_USER_CONFIG).unwrap();
        let user_link = outside.path().join("config.toml");
        symlink(&dotfiles_cfg, &user_link).unwrap();
        assert!(UserConfig::load(&user_link).is_ok());
    }

    #[cfg(not(windows))]
    #[test]
    fn default_user_config_path_requires_absolute_xdg_and_home() {
        let env = MapEnv::from_pairs([("XDG_CONFIG_HOME", "/custom/xdg"), ("HOME", "/home/alice")]);
        assert_eq!(
            default_user_config_path(&env),
            Some(PathBuf::from("/custom/xdg/secondchair/config.toml"))
        );

        let relative_xdg = MapEnv::from_pairs([
            ("XDG_CONFIG_HOME", "relative/path"),
            ("HOME", "/home/alice"),
        ]);
        assert_eq!(
            default_user_config_path(&relative_xdg),
            Some(PathBuf::from("/home/alice/.config/secondchair/config.toml"))
        );

        let abs_xdg_rel_home =
            MapEnv::from_pairs([("XDG_CONFIG_HOME", "/custom/xdg"), ("HOME", ".")]);
        assert_eq!(
            default_user_config_path(&abs_xdg_rel_home),
            Some(PathBuf::from("/custom/xdg/secondchair/config.toml"))
        );

        for bad_home in ["", ".", "./home", "relative/home"] {
            let env = MapEnv::from_pairs([("HOME", bad_home)]);
            assert_eq!(
                default_user_config_path(&env),
                None,
                "expected None for HOME={bad_home:?}"
            );
        }

        let both_relative = MapEnv::from_pairs([("XDG_CONFIG_HOME", "."), ("HOME", ".")]);
        assert_eq!(default_user_config_path(&both_relative), None);

        let empty = MapEnv::default();
        assert_eq!(default_user_config_path(&empty), None);
    }

    #[cfg(windows)]
    #[test]
    fn default_user_config_path_requires_absolute_appdata() {
        for bad in ["", ".", "relative", "C:relative", "\\drive-relative"] {
            let env = MapEnv::from_pairs([("APPDATA", bad)]);
            assert_eq!(
                default_user_config_path(&env),
                None,
                "expected None for APPDATA={bad:?}"
            );
        }
        let env = MapEnv::from_pairs([("APPDATA", "C:\\Users\\alice\\AppData\\Roaming")]);
        assert_eq!(
            default_user_config_path(&env),
            Some(PathBuf::from(
                "C:\\Users\\alice\\AppData\\Roaming\\secondchair\\config.toml"
            ))
        );
    }

    /// M1A invariant guard: keep the crate free of `reqwest` until Slice 1B.2.
    #[test]
    fn m1a_manifest_has_no_reqwest_dependency() {
        let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let manifest: toml::Value =
            toml::from_str(&fs::read_to_string(manifest_path).unwrap()).unwrap();
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(table) = manifest.get(section).and_then(toml::Value::as_table) {
                assert!(
                    !table.contains_key("reqwest"),
                    "`reqwest` must not appear in [{section}] during M1A"
                );
            }
        }
    }
}
