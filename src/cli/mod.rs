//! Command-line definitions, compatibility guards, and local M1A execution.
//!
//! Exposes the local-only commands (`run`, `status`, `reset`) and the shared
//! global flags defined in `docs/design/04-adapters-cli-and-actions.md` (§4),
//! plus hidden guard-only definitions for `dispatch`, `reconcile`, and
//! `reset --repo` so the exclusive-CI-writer guard (`03 §1`) is enforced before
//! full PR CLI execution (`status --repo`, `init`, remote dispatch/reconcile/reset)
//! lands in Slice 1B.5 and `sync` lands in Milestone 3.

pub mod output;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use chrono::{DateTime, Datelike as _, Utc};
use clap::{ArgAction, ArgGroup, Args, Parser, Subcommand, ValueEnum};
use thiserror::Error;
use tracing::debug;

use crate::cli::output::{
    BucketStatusEntry, JsonEnvelope, JsonError, ResetReport, StatusReport, run_report_error,
    write_human_error, write_human_reset, write_human_run, write_human_status, write_json_envelope,
};
use crate::clock::Clock;
use crate::config::{
    REPO_CONFIG_FILENAME, RepoConfig, UserConfig, default_user_config_path,
    is_valid_state_file_name, resolve_local_profiles,
};
use crate::env::EnvLookup;
use crate::error::{ConfigError, RemoteWriteTarget, StateError, ValidationError, exit_code};
use crate::local::state::{
    FileLocalStore, LOCAL_STATE_SCHEMA_VERSION, LocalState, ResetOptions, default_local_state_path,
};
use crate::local::subprocess::{GIT_QUERY_TIMEOUT, run_git_query};
use crate::local::{LocalRunOptions, LocalRunReport, LocalRuntime, run_local};
use crate::pr::github_var::{is_github_actions, require_ci_for_remote_write};
use crate::quota::{
    ONE_HOUR, SEVEN_DAYS, count_in_rolling_window, effective_monthly_count,
    is_valid_monthly_window_start, monthly_window_bounds, truncate_seconds,
};
use crate::types::{BucketId, CommitSha, PrNumber, ProviderName, RepoSlug, ResetDay};

const FILE_BACKEND_NAME: &str = "file";

/// Stateful, quota-aware failover router for local AI code reviewers.
#[derive(Debug, Parser)]
#[command(
    name = "secondchair",
    version,
    about = "Stateful, quota-aware failover router for local AI code reviewers",
    arg_required_else_help = true
)]
pub struct Cli {
    /// Path to repository configuration (defaults to `<repo-root>/.secondchair.toml`).
    #[arg(long, value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,

    /// Path to trusted user configuration (defaults to XDG/HOME/APPDATA config.toml).
    #[arg(long, value_name = "PATH", global = true)]
    pub user_config: Option<PathBuf>,

    /// Override local state file path (defaults to user config `state_file` or XDG/HOME/LOCALAPPDATA).
    #[arg(long, value_name = "PATH", global = true)]
    pub state_file: Option<PathBuf>,

    /// State backend selection (`auto`, `file`, or `github_actions_var`).
    #[arg(long, value_enum, default_value_t = StateBackendArg::Auto, value_name = "BACKEND", global = true)]
    pub state_backend: StateBackendArg,

    /// Emit a single uniform JSON envelope on stdout (all logs remain on stderr).
    #[arg(long, global = true)]
    pub json: bool,

    /// Increase diagnostic logging verbosity on stderr (`-v` debug, `-vv` trace).
    #[arg(short = 'v', long, action = ArgAction::Count, global = true, conflicts_with = "quiet")]
    pub verbose: u8,

    /// Suppress informational output and non-error diagnostics on stderr.
    #[arg(short = 'q', long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Commands,
}

impl Cli {
    /// Parses process arguments and enforces cross-subcommand global flag
    /// conflicts (such as `-v` before a subcommand paired with `-q` after it).
    pub fn try_parse_checked() -> Result<Self, clap::Error> {
        Self::try_parse_from_checked(std::env::args_os())
    }

    /// Parses arguments from `itr` and enforces cross-subcommand global flag
    /// conflicts.
    pub fn try_parse_from_checked<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let cli = Self::try_parse_from(itr)?;
        if cli.verbose > 0 && cli.quiet {
            return Err(<Self as clap::CommandFactory>::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                "the argument '--verbose...' cannot be used with '--quiet'",
            ));
        }
        Ok(cli)
    }
}

/// Supported values for `--state-backend`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StateBackendArg {
    #[default]
    #[value(name = "auto")]
    Auto,
    #[value(name = "file")]
    File,
    #[value(name = "github_actions_var")]
    GithubActionsVar,
}

impl StateBackendArg {
    /// Returns the canonical CLI string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::File => "file",
            Self::GithubActionsVar => "github_actions_var",
        }
    }
}

/// Top-level CLI subcommands.
///
/// Remote PR write commands (`dispatch`, `reconcile`, and `reset --repo`) are
/// hidden from `--help` until full execution lands in Slice 1B.5, but are wired
/// here so the exclusive-CI-writer guard (`03 §1`) is enforced end-to-end.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run a local review cascade across configured user profiles.
    Run(RunArgs),
    /// Inspect local quota buckets, cooldowns, and active reservations.
    Status,
    /// Clear local cooldowns (and optionally active reservations).
    Reset(ResetArgs),
    /// Dispatch a remote PR review (CI-only unless `--dry-run`; execution lands in Slice 1B.5).
    #[command(hide = true)]
    Dispatch(DispatchArgs),
    /// Reconcile pending remote PR reviews (CI-only unless `--dry-run`; execution lands in Slice 1B.5).
    #[command(hide = true)]
    Reconcile(ReconcileArgs),
}

impl Commands {
    /// Returns the canonical subcommand name emitted in `--json` envelopes.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Run(_) => "run",
            Self::Status => "status",
            Self::Reset(_) => "reset",
            Self::Dispatch(_) => "dispatch",
            Self::Reconcile(_) => "reconcile",
        }
    }
}

/// Arguments for `secondchair run`.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// Base branch or commit reference (defaults to `origin/HEAD`, then `main`, then `master`).
    #[arg(long, value_name = "BRANCH")]
    pub base: Option<String>,

    /// Evaluate profile readiness without writing state or spawning subprocesses.
    #[arg(long)]
    pub dry_run: bool,
}

/// Arguments for `secondchair reset`.
#[derive(Debug, Args)]
pub struct ResetArgs {
    /// Restrict reset to a single local quota bucket ID.
    #[arg(long, value_name = "ID", conflicts_with_all = ["repo", "provider", "clear_pending"])]
    pub bucket: Option<BucketId>,

    /// Also remove matching active reservations (retaining existing debits).
    #[arg(long, conflicts_with_all = ["repo", "provider", "clear_pending"])]
    pub clear_reservations: bool,

    /// Target GitHub repository (`owner/repo`) for remote PR state reset (CI-only).
    #[arg(long, value_name = "OWNER/REPO", hide = true)]
    pub repo: Option<RepoSlug>,

    /// Restrict remote reset to a single PR provider name.
    #[arg(long, value_name = "NAME", requires = "repo", hide = true)]
    pub provider: Option<ProviderName>,

    /// Also clear matching active remote pending receipts and advance `cleared_before_attempt`.
    #[arg(long, requires = "repo", hide = true)]
    pub clear_pending: bool,
}

/// Arguments for `secondchair dispatch` (guard-only in Slice 1B.2; execution in Slice 1B.5).
#[derive(Debug, Args)]
pub struct DispatchArgs {
    /// Target GitHub repository (`owner/repo`).
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: RepoSlug,

    /// Target pull request number.
    #[arg(long, value_name = "NUMBER")]
    pub pr: PrNumber,

    /// GitHub webhook event action (omit for manual retry).
    #[arg(long, value_name = "ACTION")]
    pub event_action: Option<String>,

    /// Evaluate routing decisions without posting comments or mutating remote state.
    #[arg(long)]
    pub dry_run: bool,

    /// Exit with code `6` when all configured providers are exhausted.
    #[arg(long)]
    pub fail_on_exhausted: bool,
}

/// Arguments for `secondchair reconcile` (guard-only in Slice 1B.2; execution in Slice 1B.5).
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("reconcile_target")
        .required(true)
        .args(["pr", "sha", "all_pending"])
))]
pub struct ReconcileArgs {
    /// Target GitHub repository (`owner/repo`).
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: RepoSlug,

    /// Reconcile a single pull request number.
    #[arg(long, value_name = "NUMBER")]
    pub pr: Option<PrNumber>,

    /// Reconcile pending receipts matching a commit SHA.
    #[arg(long, value_name = "SHA")]
    pub sha: Option<CommitSha>,

    /// Reconcile all active pending pull requests.
    #[arg(long)]
    pub all_pending: bool,

    /// Evaluate pending receipts without posting comments or mutating remote state.
    #[arg(long)]
    pub dry_run: bool,
}

/// Sanitized error returned by [`execute`].
#[derive(Debug, Error)]
pub enum CliError {
    #[error(transparent)]
    Validation(#[from] ValidationError),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    State(#[from] StateError),

    #[error("remote `{command}` execution is not yet implemented (planned for Slice 1B.5)")]
    NotImplemented { command: &'static str },
}

impl CliError {
    /// Returns the numeric CLI exit code for this error.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Validation(err) => err.exit_code(),
            Self::Config(err) => err.exit_code(),
            Self::State(err) => err.exit_code(),
            Self::NotImplemented { .. } => exit_code::RUNTIME,
        }
    }

    /// Returns a stable machine-readable error code for `--json` output.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Validation(_) => "validation_error",
            Self::Config(_) => "config_error",
            Self::State(err) => match err.exit_code() {
                exit_code::AUTH => "auth_error",
                _ => "state_error",
            },
            Self::NotImplemented { .. } => "not_implemented",
        }
    }

    /// Converts this error into a [`JsonError`] payload.
    #[must_use]
    pub fn to_json_error(&self) -> JsonError {
        JsonError {
            code: self.code(),
            exit_code: self.exit_code(),
            message: self.to_string(),
        }
    }
}

/// Structured result produced by executing a parsed CLI command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandReport {
    Run(Box<LocalRunReport>),
    Status(StatusReport),
    Reset(ResetReport),
}

/// Output bundle returned by [`execute`] before rendering to `stdout`/`stderr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandExecution {
    pub command: &'static str,
    pub report: CommandReport,
    pub warnings: Vec<String>,
}

impl CommandExecution {
    /// Returns the numeric exit code for this completed command.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match &self.report {
            CommandReport::Run(report) => report.exit_code(),
            CommandReport::Status(_) | CommandReport::Reset(_) => exit_code::SUCCESS,
        }
    }
}

/// Renders either a [`CommandExecution`] or a [`CliError`] in `--json` or
/// human-readable mode, returning the resulting process exit code.
pub fn render_outcome<WO: Write, WE: Write>(
    cli: &Cli,
    timestamp: DateTime<Utc>,
    outcome: Result<CommandExecution, CliError>,
    out: &mut WO,
    err: &mut WE,
) -> io::Result<u8> {
    match outcome {
        Ok(exec) => {
            let code = exec.exit_code();
            if cli.json {
                match exec.report {
                    CommandReport::Run(report) => {
                        let json_err = run_report_error(&report);
                        let envelope = JsonEnvelope::with_data(
                            exec.command,
                            timestamp,
                            *report,
                            exec.warnings,
                            json_err,
                        );
                        write_json_envelope(out, &envelope)?;
                    }
                    CommandReport::Status(report) => {
                        let envelope = JsonEnvelope::with_data(
                            exec.command,
                            timestamp,
                            report,
                            exec.warnings,
                            None,
                        );
                        write_json_envelope(out, &envelope)?;
                    }
                    CommandReport::Reset(report) => {
                        let envelope = JsonEnvelope::with_data(
                            exec.command,
                            timestamp,
                            report,
                            exec.warnings,
                            None,
                        );
                        write_json_envelope(out, &envelope)?;
                    }
                }
            } else {
                match exec.report {
                    CommandReport::Run(report) => {
                        write_human_run(out, err, &report, &exec.warnings, cli.quiet)?;
                    }
                    CommandReport::Status(report) => {
                        if !cli.quiet {
                            for warning in &exec.warnings {
                                writeln!(err, "warning: {warning}")?;
                            }
                        }
                        write_human_status(out, &report)?;
                    }
                    CommandReport::Reset(report) => {
                        if !cli.quiet {
                            for warning in &exec.warnings {
                                writeln!(err, "warning: {warning}")?;
                            }
                        }
                        write_human_reset(out, &report)?;
                    }
                }
            }
            Ok(code)
        }
        Err(cli_err) => {
            let code = cli_err.exit_code();
            if cli.json {
                let envelope = JsonEnvelope::error(
                    cli.command.name(),
                    timestamp,
                    Vec::new(),
                    cli_err.to_json_error(),
                );
                write_json_envelope(out, &envelope)?;
            } else {
                write_human_error(err, &cli_err.to_string(), &[], cli.quiet)?;
            }
            Ok(code)
        }
    }
}

/// Scans raw process arguments before `--` to detect `--json` and an inferred
/// subcommand name when `clap` fails to parse usage.
///
/// Mirrors `clap`'s rules for this CLI: operates on raw `OsStr` bytes (so
/// non-UTF-8 arguments never corrupt scanning), stops immediately at `--`,
/// never skips a hyphen-prefixed token as a flag value (no flag enables
/// `allow_hyphen_values`), scopes `--base` to `run` and `--bucket` to `reset`,
/// and latches the first non-flag token as the subcommand slot.
#[must_use]
pub fn infer_json_and_command<I>(args: I) -> (bool, &'static str)
where
    I: IntoIterator<Item = OsString>,
{
    let mut json = false;
    let mut command: Option<&'static str> = None;
    let mut seen_subcommand = false;
    let mut skip_next = false;

    for raw in args.into_iter().skip(1) {
        let bytes = raw.as_os_str().as_encoded_bytes();
        if bytes == b"--" {
            break;
        }
        if skip_next {
            skip_next = false;
            if !bytes.starts_with(b"-") {
                continue;
            }
        }
        if bytes == b"--json" {
            json = true;
            continue;
        }
        let takes_value = matches!(
            bytes,
            b"--config" | b"--user-config" | b"--state-file" | b"--state-backend"
        ) || (bytes == b"--base" && command == Some("run"))
            || (matches!(bytes, b"--bucket" | b"--repo" | b"--provider")
                && command == Some("reset"))
            || (matches!(bytes, b"--repo" | b"--pr" | b"--event-action")
                && command == Some("dispatch"))
            || (matches!(bytes, b"--repo" | b"--pr" | b"--sha") && command == Some("reconcile"));
        if takes_value {
            skip_next = true;
            continue;
        }
        if !bytes.starts_with(b"-") && !seen_subcommand {
            seen_subcommand = true;
            command = match bytes {
                b"run" => Some("run"),
                b"status" => Some("status"),
                b"reset" => Some("reset"),
                b"dispatch" => Some("dispatch"),
                b"reconcile" => Some("reconcile"),
                _ => None,
            };
        }
    }

    (json, command.unwrap_or("secondchair"))
}

/// Enforces the `docs/design/03-state-concurrency-and-security.md` (§1)
/// command/backend compatibility matrix and exclusive-CI-writer guard.
pub fn check_backend_and_ci(
    command: &Commands,
    backend: StateBackendArg,
    env: &dyn EnvLookup,
) -> Result<(), ValidationError> {
    let in_ci = is_github_actions(env);
    match command {
        Commands::Run(_) => {
            if in_ci {
                return Err(ValidationError::RunDisallowedInCi);
            }
            if backend == StateBackendArg::GithubActionsVar {
                return Err(ValidationError::UnsupportedBackendForCommand {
                    command: "run",
                    backend: backend.as_str(),
                    detail: "`run` requires local file state (`auto` or `file`); local subprocesses cannot use GitHub Actions variables",
                });
            }
        }
        Commands::Status => {
            if backend == StateBackendArg::GithubActionsVar {
                return Err(ValidationError::UnsupportedBackendForCommand {
                    command: "status",
                    backend: backend.as_str(),
                    detail: "local `status` requires file state (`auto` or `file`); remote PR status (`--repo`) is planned for Slice 1B.5",
                });
            }
        }
        Commands::Reset(args) if args.repo.is_none() => {
            if backend == StateBackendArg::GithubActionsVar {
                return Err(ValidationError::UnsupportedBackendForCommand {
                    command: "reset",
                    backend: backend.as_str(),
                    detail: "local `reset` requires file state (`auto` or `file`); pass `--repo <owner/repo>` for remote PR state",
                });
            }
        }
        Commands::Reset(args) => {
            if let Some(ref repo) = args.repo {
                require_ci_for_remote_write(
                    &RemoteWriteTarget::Reset {
                        repo: repo.clone(),
                        provider: args.provider.clone(),
                        clear_pending: args.clear_pending,
                    },
                    false,
                    env,
                )?;
            }
            if backend == StateBackendArg::File {
                return Err(ValidationError::UnsupportedBackendForCommand {
                    command: "reset",
                    backend: backend.as_str(),
                    detail: "remote `reset --repo` requires GitHub Actions variable state (`auto` or `github_actions_var`)",
                });
            }
        }
        Commands::Dispatch(args) => {
            require_ci_for_remote_write(
                &RemoteWriteTarget::Dispatch {
                    repo: args.repo.clone(),
                    pr: args.pr,
                },
                args.dry_run,
                env,
            )?;
            if backend == StateBackendArg::File {
                return Err(ValidationError::UnsupportedBackendForCommand {
                    command: "dispatch",
                    backend: backend.as_str(),
                    detail: "`dispatch` requires GitHub Actions variable state (`auto` or `github_actions_var`)",
                });
            }
        }
        Commands::Reconcile(args) => {
            require_ci_for_remote_write(
                &RemoteWriteTarget::Reconcile {
                    repo: args.repo.clone(),
                    pr: args.pr,
                    sha: args.sha.clone(),
                },
                args.dry_run,
                env,
            )?;
            if backend == StateBackendArg::File {
                return Err(ValidationError::UnsupportedBackendForCommand {
                    command: "reconcile",
                    backend: backend.as_str(),
                    detail: "`reconcile` requires GitHub Actions variable state (`auto` or `github_actions_var`)",
                });
            }
        }
    }
    Ok(())
}

struct ResolvedPathFlags {
    config: Option<PathBuf>,
    user_config: Option<PathBuf>,
    state_file: Option<PathBuf>,
}

/// Executes a parsed [`Cli`] command using injected working directory,
/// environment lookup, and UTC clock.
pub async fn execute(
    cli: &Cli,
    cwd: &Path,
    env: Arc<dyn EnvLookup>,
    clock: Arc<dyn Clock>,
) -> Result<CommandExecution, CliError> {
    execute_cancellable(cli, cwd, env, clock, Arc::new(AtomicBool::new(false))).await
}

/// Executes a parsed [`Cli`] command while observing `cancelled` across
/// blocking `FileLocalStore` lock acquisitions so an interrupted caller cannot
/// mutate state after waking from lock contention.
pub async fn execute_cancellable(
    cli: &Cli,
    cwd: &Path,
    env: Arc<dyn EnvLookup>,
    clock: Arc<dyn Clock>,
    cancelled: Arc<AtomicBool>,
) -> Result<CommandExecution, CliError> {
    if cli.verbose > 0 && cli.quiet {
        return Err(ValidationError::ConflictingVerbosityFlags.into());
    }
    check_backend_and_ci(&cli.command, cli.state_backend, env.as_ref())?;

    let config = cli
        .config
        .as_deref()
        .map(|path| {
            validate_non_empty_path(path, "--config")?;
            Ok::<PathBuf, ValidationError>(resolve_against_cwd(cwd, path))
        })
        .transpose()?;
    let user_config = cli
        .user_config
        .as_deref()
        .map(|path| {
            validate_non_empty_path(path, "--user-config")?;
            Ok::<PathBuf, ValidationError>(resolve_against_cwd(cwd, path))
        })
        .transpose()?;
    let state_file = cli
        .state_file
        .as_deref()
        .map(|path| {
            validate_state_file_flag(path)?;
            Ok::<PathBuf, ValidationError>(resolve_against_cwd(cwd, path))
        })
        .transpose()?;
    let paths = ResolvedPathFlags {
        config,
        user_config,
        state_file,
    };

    match &cli.command {
        Commands::Run(args) => execute_run(&paths, args, cwd, env, clock, cancelled).await,
        Commands::Status => execute_status(&paths, env.as_ref(), clock, cancelled).await,
        Commands::Reset(args) if args.repo.is_none() => {
            execute_reset(&paths, args, env.as_ref(), clock, cancelled).await
        }
        Commands::Reset(_) | Commands::Dispatch(_) | Commands::Reconcile(_) => {
            Err(CliError::NotImplemented {
                command: cli.command.name(),
            })
        }
    }
}

async fn execute_run(
    paths: &ResolvedPathFlags,
    args: &RunArgs,
    cwd: &Path,
    env: Arc<dyn EnvLookup>,
    clock: Arc<dyn Clock>,
    cancelled: Arc<AtomicBool>,
) -> Result<CommandExecution, CliError> {
    if let Some(ref base) = args.base
        && !is_valid_base_ref(base)
    {
        return Err(ValidationError::InvalidBaseRef.into());
    }

    let user_cfg_path = match &paths.user_config {
        Some(path) => path.clone(),
        None => default_user_config_path(env.as_ref())
            .ok_or(ValidationError::UnresolvableUserConfigPath)?,
    };
    debug!(path = %user_cfg_path.display(), "loading user config");
    let user_cfg = UserConfig::load(&user_cfg_path)?;

    let worktree_root = resolve_worktree_root(cwd, env.as_ref()).await;
    debug!(worktree_root = %worktree_root.display(), "resolved worktree root");

    let repo_cfg = match &paths.config {
        Some(path) => {
            debug!(path = %path.display(), "loading explicit repository config");
            Some(RepoConfig::load(path)?)
        }
        None => {
            let default_path = worktree_root.join(REPO_CONFIG_FILENAME);
            match RepoConfig::load(&default_path) {
                Ok(cfg) => {
                    debug!(path = %default_path.display(), "loaded repository config");
                    Some(cfg)
                }
                Err(ConfigError::NotFound { .. }) => {
                    debug!(path = %default_path.display(), "no repository config found; using user default_order");
                    None
                }
                Err(err) => return Err(err.into()),
            }
        }
    };

    let profiles = resolve_local_profiles(&user_cfg, repo_cfg.as_ref())?;
    let state_path = resolve_state_file_path(
        paths.state_file.as_deref(),
        user_cfg.state_file.as_deref(),
        env.as_ref(),
    )?;

    let base_ref = match &args.base {
        Some(base) => base.clone(),
        None => resolve_default_base_ref(&worktree_root, env.as_ref()).await?,
    };
    let head_sha = resolve_head_sha(&worktree_root, env.as_ref()).await;
    debug!(
        base_ref = %base_ref,
        state_file = %state_path.display(),
        profile_count = profiles.len(),
        dry_run = args.dry_run,
        "starting local run"
    );

    let mut warnings = Vec::new();
    if profiles.is_empty() {
        warnings.push(
            "no local profiles configured in [local].profiles or user config default_order"
                .to_owned(),
        );
    }

    let store = FileLocalStore::with_clock(state_path, clock).with_cancel_flag(cancelled);
    let rt = LocalRuntime {
        worktree_root,
        base_ref,
        head_sha,
        repo: None,
        env,
    };
    let report = run_local(
        &profiles,
        &store,
        &rt,
        LocalRunOptions {
            dry_run: args.dry_run,
        },
    )
    .await?;

    Ok(CommandExecution {
        command: "run",
        report: CommandReport::Run(Box::new(report)),
        warnings,
    })
}

async fn execute_status(
    paths: &ResolvedPathFlags,
    env: &dyn EnvLookup,
    clock: Arc<dyn Clock>,
    cancelled: Arc<AtomicBool>,
) -> Result<CommandExecution, CliError> {
    let warnings = validate_explicit_repo_config(paths.config.as_deref(), "status")?;
    let user_cfg = load_optional_user_config(paths.user_config.as_deref(), env)?;
    let state_path = resolve_state_file_path(
        paths.state_file.as_deref(),
        user_cfg.as_ref().and_then(|cfg| cfg.state_file.as_deref()),
        env,
    )?;

    let store = FileLocalStore::with_clock(state_path.clone(), Arc::clone(&clock))
        .with_cancel_flag(cancelled);
    let (mut state, state_exists) = store.load_with_exists().await?;
    let now = truncate_seconds(clock.now());
    state.prune_expired(now);

    let report = build_status_report(&state_path, state_exists, &state, user_cfg.as_ref(), now);
    Ok(CommandExecution {
        command: "status",
        report: CommandReport::Status(report),
        warnings,
    })
}

async fn execute_reset(
    paths: &ResolvedPathFlags,
    args: &ResetArgs,
    env: &dyn EnvLookup,
    clock: Arc<dyn Clock>,
    cancelled: Arc<AtomicBool>,
) -> Result<CommandExecution, CliError> {
    let warnings = validate_explicit_repo_config(paths.config.as_deref(), "reset")?;
    let user_cfg = if paths.user_config.is_some() || paths.state_file.is_none() {
        load_optional_user_config(paths.user_config.as_deref(), env)?
    } else {
        None
    };
    let state_path = resolve_state_file_path(
        paths.state_file.as_deref(),
        user_cfg.as_ref().and_then(|cfg| cfg.state_file.as_deref()),
        env,
    )?;

    let store = FileLocalStore::with_clock(state_path.clone(), clock).with_cancel_flag(cancelled);
    let summary = store
        .reset(ResetOptions {
            bucket: args.bucket.clone(),
            clear_reservations: args.clear_reservations,
        })
        .await?;

    let report = ResetReport {
        backend: FILE_BACKEND_NAME,
        state_file: state_path.display().to_string(),
        bucket: args.bucket.clone(),
        clear_reservations: args.clear_reservations,
        changed: summary.changed(),
        cleared_cooldowns: summary.cleared_cooldowns,
        cleared_reservations: summary.cleared_reservations,
    };
    Ok(CommandExecution {
        command: "reset",
        report: CommandReport::Reset(report),
        warnings,
    })
}

/// Validates an explicitly supplied `--config` on local `status`/`reset` so
/// missing, symlinked, or malformed files (or a user config passed by mistake)
/// fail closed with exit `2`, while warning that repository config does not
/// select local state.
fn validate_explicit_repo_config(
    explicit: Option<&Path>,
    command: &'static str,
) -> Result<Vec<String>, ConfigError> {
    let Some(path) = explicit else {
        return Ok(Vec::new());
    };
    let _ = RepoConfig::load(path)?;
    Ok(vec![format!(
        "`--config` does not select local state for `{command}`; use `--user-config` or `--state-file` instead"
    )])
}

fn load_optional_user_config(
    explicit: Option<&Path>,
    env: &dyn EnvLookup,
) -> Result<Option<UserConfig>, ConfigError> {
    match explicit {
        Some(path) => UserConfig::load(path).map(Some),
        None => {
            let Some(path) = default_user_config_path(env) else {
                return Ok(None);
            };
            match UserConfig::load(&path) {
                Ok(cfg) => Ok(Some(cfg)),
                Err(ConfigError::NotFound { .. }) => Ok(None),
                Err(err) => Err(err),
            }
        }
    }
}

fn resolve_state_file_path(
    cli_override: Option<&Path>,
    user_cfg_override: Option<&Path>,
    env: &dyn EnvLookup,
) -> Result<PathBuf, ValidationError> {
    if let Some(path) = cli_override {
        return validate_state_file_flag(path);
    }
    if let Some(path) = user_cfg_override {
        if !path.is_absolute() || !is_valid_state_file_name(path) {
            return Err(ValidationError::InvalidStateFilePath);
        }
        return Ok(path.to_path_buf());
    }
    default_local_state_path(env).ok_or(ValidationError::UnresolvableStateFilePath)
}

fn resolve_against_cwd(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn validate_non_empty_path(path: &Path, flag: &'static str) -> Result<(), ValidationError> {
    if path.as_os_str().is_empty() {
        Err(ValidationError::EmptyPathFlag { flag })
    } else {
        Ok(())
    }
}

fn validate_state_file_flag(path: &Path) -> Result<PathBuf, ValidationError> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let starts_with_tilde =
        bytes == b"~" || bytes.starts_with(b"~/") || (cfg!(windows) && bytes.starts_with(b"~\\"));
    if starts_with_tilde || !is_valid_state_file_name(path) {
        Err(ValidationError::InvalidStateFileFlag)
    } else {
        Ok(path.to_path_buf())
    }
}

fn is_valid_base_ref(value: &str) -> bool {
    !value.trim().is_empty()
        && !value.starts_with('-')
        && !value.bytes().any(|b| matches!(b, b'\0' | b'\n' | b'\r'))
}

async fn resolve_worktree_root(cwd: &Path, env: &dyn EnvLookup) -> PathBuf {
    if let Some(top) = run_git_query(
        cwd,
        env,
        &["rev-parse", "--show-toplevel"],
        GIT_QUERY_TIMEOUT,
    )
    .await
        && !top.is_empty()
        && !top.bytes().any(|b| matches!(b, b'\0' | b'\n' | b'\r'))
    {
        let candidate = PathBuf::from(top);
        if candidate.is_dir() {
            return candidate;
        }
    }
    cwd.to_path_buf()
}

/// Resolves the default `--base` reference in `worktree_root` via
/// `origin/HEAD` → `main` → `master`, failing with
/// [`ValidationError::UnresolvableBaseRef`] (exit `2`) if none resolve to a
/// commit.
pub async fn resolve_default_base_ref(
    worktree_root: &Path,
    env: &dyn EnvLookup,
) -> Result<String, ValidationError> {
    if git_ref_is_commit(worktree_root, env, "refs/remotes/origin/HEAD").await {
        if let Some(symref) = run_git_query(
            worktree_root,
            env,
            &[
                "symbolic-ref",
                "--quiet",
                "--short",
                "refs/remotes/origin/HEAD",
            ],
            GIT_QUERY_TIMEOUT,
        )
        .await
            && is_valid_base_ref(&symref)
        {
            return Ok(symref);
        }
        return Ok("origin/HEAD".to_owned());
    }

    if git_ref_is_commit(worktree_root, env, "refs/heads/main").await {
        return Ok("main".to_owned());
    }

    if git_ref_is_commit(worktree_root, env, "refs/heads/master").await {
        return Ok("master".to_owned());
    }

    Err(ValidationError::UnresolvableBaseRef)
}

async fn resolve_head_sha(worktree_root: &Path, env: &dyn EnvLookup) -> Option<CommitSha> {
    let raw = run_git_query(
        worktree_root,
        env,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        GIT_QUERY_TIMEOUT,
    )
    .await?;
    CommitSha::try_from(raw.to_ascii_lowercase()).ok()
}

async fn git_ref_is_commit(worktree_root: &Path, env: &dyn EnvLookup, git_ref: &str) -> bool {
    if !is_valid_base_ref(git_ref) {
        return false;
    }
    let spec = format!("{git_ref}^{{commit}}");
    run_git_query(
        worktree_root,
        env,
        &["rev-parse", "--verify", "--quiet", &spec],
        GIT_QUERY_TIMEOUT,
    )
    .await
    .is_some_and(|out| !out.is_empty())
}

#[derive(Default)]
struct ConfiguredBucketMeta {
    profiles: Vec<ProviderName>,
    hourly_cap: Option<NonZeroU32>,
    rolling_7d_cap: Option<NonZeroU32>,
    monthly_cap: Option<NonZeroU32>,
    reset_day: Option<ResetDay>,
}

fn build_status_report(
    state_path: &Path,
    state_exists: bool,
    state: &LocalState,
    user_cfg: Option<&UserConfig>,
    now: DateTime<Utc>,
) -> StatusReport {
    let mut configured: BTreeMap<BucketId, ConfiguredBucketMeta> = BTreeMap::new();
    let mut all_buckets: BTreeSet<BucketId> = state.buckets.keys().cloned().collect();

    if let Some(cfg) = user_cfg {
        for (profile_id, profile) in &cfg.profiles {
            let bucket_id = profile.bucket().clone();
            all_buckets.insert(bucket_id.clone());
            let meta = configured.entry(bucket_id).or_default();
            meta.profiles.push(profile_id.clone());
            meta.hourly_cap = profile.hourly_cap();
            meta.rolling_7d_cap = profile.rolling_7d_cap();
            meta.monthly_cap = profile.monthly_cap();
            meta.reset_day = Some(profile.reset_day());
        }
    }

    let mut active_by_bucket: BTreeMap<BucketId, usize> = BTreeMap::new();
    for res in state.active_reservations.values() {
        all_buckets.insert(res.bucket.clone());
        *active_by_bucket.entry(res.bucket.clone()).or_insert(0) += 1;
    }

    let mut buckets = Vec::with_capacity(all_buckets.len());
    for bucket_id in all_buckets {
        let meta = configured.remove(&bucket_id);
        let entry = state.buckets.get(&bucket_id);
        let reset_day = meta.as_ref().and_then(|m| m.reset_day).unwrap_or_default();

        let (hourly_count, rolling_7d_count, monthly_count, monthly_window_start) = match entry {
            Some(b) => {
                let h = count_in_rolling_window(&b.dispatch_timestamps, now, ONE_HOUR);
                let d7 = count_in_rolling_window(&b.dispatch_timestamps, now, SEVEN_DAYS);
                let (m_count, m_start) = effective_monthly_display(
                    b.monthly_window_start,
                    b.monthly_count,
                    now,
                    reset_day,
                );
                (h, d7, m_count, m_start)
            }
            None => (0, 0, 0, None),
        };

        let active_reservations = active_by_bucket.get(&bucket_id).copied().unwrap_or(0);
        let is_configured = meta.is_some();
        let (profiles, hourly_cap, rolling_7d_cap, monthly_cap, reported_reset_day) = match meta {
            Some(m) => (
                m.profiles,
                m.hourly_cap.map(NonZeroU32::get),
                m.rolling_7d_cap.map(NonZeroU32::get),
                m.monthly_cap.map(NonZeroU32::get),
                m.monthly_cap.and(m.reset_day),
            ),
            None => (Vec::new(), None, None, None, None),
        };

        buckets.push(BucketStatusEntry {
            bucket: bucket_id,
            profiles,
            configured: is_configured,
            hourly_count,
            hourly_cap,
            rolling_7d_count,
            rolling_7d_cap,
            monthly_count,
            monthly_cap,
            monthly_window_start,
            reset_day: reported_reset_day,
            active_reservations,
            cooldown_until: entry.and_then(|b| b.cooldown_until),
            cooldown_kind: entry.and_then(|b| b.cooldown_kind),
            cooldown_reason: entry.and_then(|b| b.cooldown_reason),
            last_dispatched_at: entry.and_then(|b| b.last_dispatched_at),
            last_succeeded_at: entry.and_then(|b| b.last_succeeded_at),
        });
    }

    let default_order = user_cfg
        .map(|cfg| cfg.default_order.clone())
        .unwrap_or_default();

    StatusReport {
        backend: FILE_BACKEND_NAME,
        state_file: state_path.display().to_string(),
        state_exists,
        schema_version: if state_exists {
            state.schema_version
        } else {
            LOCAL_STATE_SCHEMA_VERSION
        },
        updated_at: state_exists.then_some(truncate_seconds(state.updated_at)),
        default_order,
        buckets,
        active_reservations: state.active_reservations.values().cloned().collect(),
    }
}

fn effective_monthly_display(
    stored_start: Option<DateTime<Utc>>,
    stored_count: u32,
    now: DateTime<Utc>,
    reset_day: ResetDay,
) -> (u32, Option<DateTime<Utc>>) {
    let Some(ws) = stored_start else {
        return (0, None);
    };
    if is_valid_monthly_window_start(ws)
        && let Ok(day) = u8::try_from(ws.day())
        && let Ok(stored_day) = ResetDay::new(day)
        && let Some((_, stored_end)) = monthly_window_bounds(ws, stored_day)
        && now >= stored_end
    {
        return (0, None);
    }
    let count = effective_monthly_count(Some(ws), stored_count, now, reset_day);
    (count, Some(ws))
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::*;
    use crate::env::test_support::MapEnv;

    #[test]
    fn clap_command_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn global_flags_work_before_and_after_subcommand() {
        let before = Cli::try_parse_from([
            "secondchair",
            "--json",
            "-vv",
            "--state-backend",
            "github_actions_var",
            "--config",
            "repo.toml",
            "--user-config",
            "user.toml",
            "--state-file",
            "/tmp/state.json",
            "run",
            "--base",
            "develop",
            "--dry-run",
        ])
        .unwrap();
        assert!(before.json);
        assert_eq!(before.verbose, 2);
        assert!(!before.quiet);
        assert_eq!(before.state_backend, StateBackendArg::GithubActionsVar);
        assert_eq!(before.config.as_deref(), Some(Path::new("repo.toml")));
        assert_eq!(before.user_config.as_deref(), Some(Path::new("user.toml")));
        assert_eq!(
            before.state_file.as_deref(),
            Some(Path::new("/tmp/state.json"))
        );

        let after = Cli::try_parse_from([
            "secondchair",
            "run",
            "--dry-run",
            "--json",
            "-q",
            "--state-backend",
            "file",
        ])
        .unwrap();
        assert!(after.json);
        assert!(after.quiet);
        assert_eq!(after.verbose, 0);
        assert_eq!(after.state_backend, StateBackendArg::File);

        assert!(Cli::try_parse_from_checked(["secondchair", "-v", "run", "-q"]).is_err());
        assert!(Cli::try_parse_from_checked(["secondchair", "-q", "run", "-v"]).is_err());
        assert!(Cli::try_parse_from_checked(["secondchair", "-v", "-q", "run"]).is_err());
        assert!(Cli::try_parse_from_checked(["secondchair", "run", "-v", "-q"]).is_err());
        assert!(Cli::try_parse_from_checked(["secondchair"]).is_err());
        assert!(Cli::try_parse_from_checked(["secondchair", "dispatch"]).is_err());
        assert!(Cli::try_parse_from_checked(["secondchair", "status", "--repo", "a/b"]).is_err());
        assert!(Cli::try_parse_from_checked(["secondchair", "reset", "--bucket", "none"]).is_err());
    }

    #[test]
    fn infer_json_and_command_matches_clap_for_values_double_dash_and_subcommands() {
        let to_os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--json", "run", "--bogus"])),
            (true, "run")
        );
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "status", "--json", "--bogus"])),
            (true, "status")
        );
        // Hyphen-prefixed tokens are never consumed as flag values by `clap`.
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "run", "--base", "--json"])),
            (true, "run")
        );
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--config", "--json", "status"])),
            (true, "status")
        );
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--base", "--json", "run"])),
            (true, "run")
        );
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--config", "run", "reset"])),
            (false, "reset")
        );
        // `--` always terminates scanning, even directly after a value-taking flag.
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--", "--json", "run"])),
            (false, "secondchair")
        );
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--config", "--", "--json"])),
            (false, "secondchair")
        );
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--config", "--", "run", "--json"])),
            (false, "secondchair")
        );
        // Recognized remote subcommands still report their own name on usage errors.
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "dispatch", "run", "--json"])),
            (true, "dispatch")
        );
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--json", "reconcile", "--bogus"])),
            (true, "reconcile")
        );
        // Unrecognized first positional latches the subcommand slot.
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "sync", "run", "--json"])),
            (true, "secondchair")
        );
        assert_eq!(
            infer_json_and_command(to_os(&["secondchair", "--json", "sync", "status"])),
            (true, "secondchair")
        );
        // Non-UTF-8 first positional also latches the subcommand slot on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            assert_eq!(
                infer_json_and_command(vec![
                    OsString::from("secondchair"),
                    OsString::from_vec(vec![0xff]),
                    OsString::from("--json"),
                    OsString::from("run"),
                ]),
                (true, "secondchair")
            );
        }
    }

    #[test]
    fn backend_and_ci_matrix_is_enforced() {
        let local_env = MapEnv::default();
        let ci_env = MapEnv::from_pairs([("GITHUB_ACTIONS", "true")]);
        let run_cmd = Commands::Run(RunArgs {
            base: None,
            dry_run: false,
        });
        let status_cmd = Commands::Status;
        let reset_cmd = Commands::Reset(ResetArgs {
            bucket: None,
            clear_reservations: false,
            repo: None,
            provider: None,
            clear_pending: false,
        });
        let repo: RepoSlug = "acme/secondchair".parse().unwrap();
        let pr = PrNumber::try_from(42).unwrap();
        let remote_reset = Commands::Reset(ResetArgs {
            bucket: None,
            clear_reservations: false,
            repo: Some(repo.clone()),
            provider: None,
            clear_pending: false,
        });
        let dispatch_write = Commands::Dispatch(DispatchArgs {
            repo: repo.clone(),
            pr,
            event_action: None,
            dry_run: false,
            fail_on_exhausted: false,
        });
        let dispatch_dry = Commands::Dispatch(DispatchArgs {
            repo: repo.clone(),
            pr,
            event_action: None,
            dry_run: true,
            fail_on_exhausted: false,
        });
        let reconcile_write = Commands::Reconcile(ReconcileArgs {
            repo: repo.clone(),
            pr: Some(pr),
            sha: None,
            all_pending: false,
            dry_run: false,
        });
        let reconcile_dry = Commands::Reconcile(ReconcileArgs {
            repo,
            pr: None,
            sha: None,
            all_pending: true,
            dry_run: true,
        });

        assert!(check_backend_and_ci(&run_cmd, StateBackendArg::Auto, &local_env).is_ok());
        assert!(check_backend_and_ci(&run_cmd, StateBackendArg::File, &local_env).is_ok());
        assert_eq!(
            check_backend_and_ci(&run_cmd, StateBackendArg::GithubActionsVar, &local_env)
                .unwrap_err()
                .exit_code(),
            2
        );
        assert!(matches!(
            check_backend_and_ci(&run_cmd, StateBackendArg::Auto, &ci_env),
            Err(ValidationError::RunDisallowedInCi)
        ));

        // Local status and reset work in CI with auto/file, but reject github_actions_var.
        assert!(check_backend_and_ci(&status_cmd, StateBackendArg::Auto, &ci_env).is_ok());
        assert!(check_backend_and_ci(&status_cmd, StateBackendArg::File, &ci_env).is_ok());
        assert!(matches!(
            check_backend_and_ci(&status_cmd, StateBackendArg::GithubActionsVar, &local_env),
            Err(ValidationError::UnsupportedBackendForCommand {
                command: "status",
                backend: "github_actions_var",
                ..
            })
        ));
        assert!(check_backend_and_ci(&reset_cmd, StateBackendArg::Auto, &ci_env).is_ok());
        assert!(matches!(
            check_backend_and_ci(&reset_cmd, StateBackendArg::GithubActionsVar, &ci_env),
            Err(ValidationError::UnsupportedBackendForCommand {
                command: "reset",
                backend: "github_actions_var",
                ..
            })
        ));

        // Remote writes outside CI fail with RemoteWriteRequiresCi (exit 2).
        for (cmd, expected) in [
            (&dispatch_write, "dispatch"),
            (&reconcile_write, "reconcile"),
            (&remote_reset, "reset"),
        ] {
            let err = check_backend_and_ci(cmd, StateBackendArg::Auto, &local_env).unwrap_err();
            assert_eq!(err.exit_code(), 2);
            assert!(
                matches!(err, ValidationError::RemoteWriteRequiresCi { ref target } if target.command() == expected),
                "unexpected error for {expected}: {err:?}"
            );
            // Allowed inside CI with auto / github_actions_var, rejected with file.
            assert!(check_backend_and_ci(cmd, StateBackendArg::Auto, &ci_env).is_ok());
            assert!(check_backend_and_ci(cmd, StateBackendArg::GithubActionsVar, &ci_env).is_ok());
            assert!(matches!(
                check_backend_and_ci(cmd, StateBackendArg::File, &ci_env),
                Err(ValidationError::UnsupportedBackendForCommand {
                    backend: "file",
                    ..
                })
            ));
        }

        // `--dry-run` on dispatch/reconcile is permitted outside CI.
        for cmd in [&dispatch_dry, &reconcile_dry] {
            assert!(check_backend_and_ci(cmd, StateBackendArg::Auto, &local_env).is_ok());
            assert!(
                check_backend_and_ci(cmd, StateBackendArg::GithubActionsVar, &local_env).is_ok()
            );
            assert!(matches!(
                check_backend_and_ci(cmd, StateBackendArg::File, &local_env),
                Err(ValidationError::UnsupportedBackendForCommand {
                    backend: "file",
                    ..
                })
            ));
        }
    }

    #[test]
    fn base_ref_and_state_file_validators_reject_invalid_inputs() {
        assert!(is_valid_base_ref("main"));
        assert!(is_valid_base_ref("origin/release/1.0"));
        assert!(!is_valid_base_ref(""));
        assert!(!is_valid_base_ref("   "));
        assert!(!is_valid_base_ref("-main"));
        assert!(!is_valid_base_ref("--output=/tmp/x"));
        assert!(!is_valid_base_ref("main\0"));
        assert!(!is_valid_base_ref("main\nother"));

        assert!(validate_state_file_flag(Path::new("/tmp/state.json")).is_ok());
        assert!(validate_state_file_flag(Path::new("local-state.json")).is_ok());
        assert!(validate_state_file_flag(Path::new("/tmp/.hidden")).is_ok());
        for bad in [
            "",
            "/",
            ".",
            "..",
            "/tmp/dir/",
            "dir/",
            "/tmp/.",
            "/tmp/..",
            "~",
            "~/state.json",
        ] {
            assert!(
                validate_state_file_flag(Path::new(bad)).is_err(),
                "expected rejection for --state-file={bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn execute_resolves_relative_path_flags_against_injected_cwd() {
        use std::fs;
        use tempfile::tempdir;

        use crate::clock::test_support::FixedClock;

        let dir = tempdir().unwrap();
        let sub = dir.path().join("workspace");
        fs::create_dir(&sub).unwrap();
        fs::write(
            sub.join("user.toml"),
            "schema_version = 1\ndefault_order = []\n",
        )
        .unwrap();
        fs::write(sub.join("repo.toml"), "schema_version = 1\n").unwrap();

        let cli = Cli::try_parse_from_checked([
            "secondchair",
            "--config",
            "repo.toml",
            "--user-config",
            "user.toml",
            "--state-file",
            "state.json",
            "status",
        ])
        .unwrap();

        let exec = execute(
            &cli,
            &sub,
            Arc::new(MapEnv::default()),
            Arc::new(FixedClock::new(Utc::now())),
        )
        .await
        .unwrap();
        assert_eq!(exec.warnings.len(), 1);
        match exec.report {
            CommandReport::Status(report) => {
                assert_eq!(
                    report.state_file,
                    sub.join("state.json").display().to_string()
                );
                assert!(!report.state_exists);
            }
            other => panic!("expected Status report, got {other:?}"),
        }
    }
}
