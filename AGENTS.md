# AGENTS.md

Repository guidance for coding agents and contributors working on `secondchair`.

## Architecture & Source of Truth

The architecture is locked in `docs/design/` (see [`docs/design/00-overview.md`](docs/design/00-overview.md) through [`docs/design/06-roadmap-and-verification.md`](docs/design/06-roadmap-and-verification.md)). Implement work in the behavior-sized slices defined in `docs/design/06-roadmap-and-verification.md` without pulling later-milestone scope forward.

### Current Status (Slice 1A.4 — Milestone 1A Complete)

Slices 1A.1 (crate skeleton, core types, and config trust boundary), 1A.2 (shared UTC quota math, local state, and locked file store), 1A.3 (local subprocess runner, `coderabbit-cli`/`command` adapters, and `run_local()` cascade), and 1A.4 (local CLI binary, command/backend guards, uniform `--json` envelope, stderr-only `tracing`, and signal teardown) are implemented:

```text
Cargo.toml                  # edition = "2024", rust-version = "1.89", [lints], M1A deps only (no reqwest)
clippy.toml                 # disallows std::collections::{HashMap,HashSet}
src/
  lib.rs                    # #![forbid(unsafe_code)]; internal-only library target
  main.rs                   # Thin entrypoint: clap parse, stderr tracing init, SIGINT/SIGTERM teardown, exit codes
  types.rs                  # Validated newtypes (RepoSlug, CommitSha, PrNumber, ProviderName, BucketId, ResetDay) & M1A enums
  error.rs                  # exit_code constants, ValidationError, ConfigError, StateError (M1A variants)
  clock.rs                  # Clock trait & SystemClock
  env.rs                    # EnvLookup trait (get + vars_with_prefix) & OsEnv
  quota.rs                  # Shared UTC rolling 1h/7d & monthly reset_day quota math (checked arithmetic)
  config/
    mod.rs                  # UserConfig, LocalProfileConfig, RepoConfig ([local] only), resolve_local_profiles
    validate.rs             # Cross-field validation, NonZeroU32 cap upper bounds, FORBIDDEN_SHELLS
  local/
    mod.rs                  # LocalRuntime, LocalOutcome, LocalAdapter, LocalRunReport, run_local()
    state.rs                # LocalState, LocalReservation, FileLocalStore (spawn_blocking File::lock + atomic persist, orphan sweep)
    subprocess.rs           # env_clear() allowlist, git query helper, single-pass placeholders, git_diff stdin, 10 MiB caps, process-group SIGKILL
    coderabbit_cli.rs       # Structured `coderabbit review --agent` NDJSON adapter + exit-code fallback
    command.rs              # Generic exit-code `command` adapter
  cli/
    mod.rs                  # clap CLI (`run`, `status`, `reset`), backend/CI matrix guards, default `--base` resolution
    output.rs               # Uniform `--json` envelope (schema_version = 1) & human formatters
tests/
  local_state.rs            # Multi-process locking, unlocked sleep, dead-PID orphan sweep, and manifest invariant tests
  local_adapters.rs         # Subprocess allowlist, placeholders, git_diff, NDJSON, 10 MiB cap, timeout/cancel killpg, run_local tests
  cli.rs                    # Binary integration tests: exit codes, `--json` envelope, CI/backend guards, `--base`, `status`, `reset`, SIGTERM
```

Because local subprocesses run in their own Unix process group (`process_group(0)`), `src/main.rs` registers `SIGINT`/`SIGTERM` handlers (via `tokio::signal`, or Ctrl-C elsewhere) before execution and drops the in-flight future on termination so `ProcessGroupGuard` kills the active process group before exiting (`130`/`143`). PR-only modules (`src/github/`, `src/pr/`), remote CLI subcommands/flags (`dispatch`, `reconcile`, `init`, `--repo`), and the config compiler (`src/compiler/`, `sync`) belong to later slices (M1B/M3).

## Non-Negotiable Invariants

1. **Toolchain & safety:** Rust Edition `2024`, `rust-version = "1.89"`, and `#![forbid(unsafe_code)]` (also enforced in `Cargo.toml` under `[lints.rust]`). Never use `std::env::set_var` (unsafe in Edition 2024); inject `EnvLookup` instead.
2. **Deterministic collections:** `clippy.toml` disallows `std::collections::HashMap` and `std::collections::HashSet`, and `[lints.clippy]` sets `disallowed_types = "deny"`. Always use `BTreeMap` and `BTreeSet` (mandatory for deterministic serialization in `state` and `compiler`, enforced crate-wide as a fail-closed guardrail).
3. **M1A dependency isolation:** Keep M1A (Slices 1A.1–1A.4) completely free of `reqwest`, GitHub client code, and PR routing state (`src/github/`, `src/pr/`, `PrState`, `AttemptStatus`, `TriggerMode`, `BreakerScope`).
4. **Two-file config trust boundary (ADR-006):**
   - `UserConfig` (`$XDG_CONFIG_HOME/secondchair/config.toml`, fallback `~/.config/secondchair/config.toml`, Windows `%APPDATA%\secondchair\config.toml`) is **trusted** and owns all executable profile definitions (`kind`, `argv`, `stdin_mode`, `env_passthrough`, `api_key_env`, `bucket`, caps, timeouts, `state_file`). Every base directory env var (`XDG_CONFIG_HOME`, `HOME`, `APPDATA`) and any configured `state_file` must be non-empty and absolute (`~` is not expanded); `default_user_config_path` fails closed (`None`) otherwise.
   - `RepoConfig` (`.secondchair.toml`) is **semi-trusted** and may **never** accept `argv`, `env_passthrough`, `api_key_env`, `state_file`, or inline executable profiles; under `[local]` (must be a TOML table, not a positional array) it may only list approved profile IDs (`profiles = [...]`). `RepoConfig::load` refuses symlinks (`ConfigError::SymlinkRefused`).
   - Missing profile references must fail with `ValidationError::UnknownProfile` (exit code `2`). Both `UserConfig` and `RepoConfig` deserialize through private raw schemas via `TryFrom` so validation cannot be bypassed, and `resolve_local_profiles` re-validates before returning.
5. **TOML-only input & strict Serde:** Parse TOML only in v1 (no YAML input parser). Put `#[serde(deny_unknown_fields)]` on every config struct and **never** combine `#[serde(flatten)]` with `#[serde(deny_unknown_fields)]`.
6. **Shell denylist is a guardrail, not a sandbox:** `config::validate::FORBIDDEN_SHELLS` guards `argv[0]` against accidental shell misuse in trusted user config. It is **not** a security boundary against untrusted repositories.
7. **Validated caps & bounds:** All numeric quota caps (`hourly_cap`, `rolling_7d_cap`, `monthly_cap`, `credits_per_dispatch`) use `NonZeroU32` bounded to `1..=1_000_000`. Fallback cooldowns are bounded to `1..=1_440` minutes. `ResetDay` is `1..=28`.
8. **No secret leakage:** Never embed raw secret values—or rejected raw `api_key_env` / `env_passthrough` strings (which could be accidentally pasted secrets)—in error messages, `Debug` output, logs, `--json` output, or persisted state. `ConfigError::TomlParse` must never retain the raw `toml::de::Error` (keep only safe path, 1-based line/column, and a `&'static str` message), `CodeRabbitCliProfile` / `CommandProfile` redact `argv`, `api_key_env`, `env_passthrough`, and `rate_limit_patterns` in `Debug`, and `UserConfig` / `LocalProfileConfig` do not derive `Serialize`.
9. **Internal library API:** `src/lib.rs` exists for internal modularity and integration tests; do not treat it as a stable public Rust API until `1.0`.
10. **Lockfile:** Keep `Cargo.lock` committed. Keep `publish = false` and do not add a license or enable publishing without explicit direction.

## Verification Commands

Run these after every change:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```
