# AGENTS.md

Repository guidance for coding agents and contributors working on `secondchair`.

## Architecture & Source of Truth

The architecture is locked in `docs/design/` (see [`docs/design/00-overview.md`](docs/design/00-overview.md) through [`docs/design/06-roadmap-and-verification.md`](docs/design/06-roadmap-and-verification.md)). Implement work in the behavior-sized slices defined in `docs/design/06-roadmap-and-verification.md` without pulling later-milestone scope forward.

### Current Status (Slice 1B.1 — Milestone 1A Complete, M1B In Progress)

Milestone 1A (Slices 1A.1–1A.4) and **Slice 1B.1** (pure PR state, deterministic 4-step compaction, and pure PR state-machine transitions — zero network) are implemented:

```text
Cargo.toml                  # edition = "2024", rust-version = "1.89", [lints]; no reqwest yet (dev-only `proptest = "1"`)
clippy.toml                 # disallows std::collections::{HashMap,HashSet}
src/
  lib.rs                    # #![forbid(unsafe_code)]; internal-only library target
  main.rs                   # Thin entrypoint: clap parse, stderr tracing init, SIGINT/SIGTERM teardown, exit codes
  types.rs                  # Validated newtypes & enums (incl. M1B `TriggerMode`, `BreakerScope`, `AttemptStatus`)
  error.rs                  # exit_code constants, ValidationError, ConfigError, StateError (incl. `RepositoryMismatch`, `BudgetExceeded`)
  clock.rs                  # Clock trait & SystemClock
  env.rs                    # EnvLookup trait (get + vars_with_prefix) & OsEnv
  quota.rs                  # Shared UTC rolling 1h/7d, retry-after clamping, & monthly reset_day quota math (checked arithmetic)
  config/
    mod.rs                  # UserConfig, LocalProfileConfig, RepoConfig ([local] only), resolve_local_profiles
    validate.rs             # Cross-field validation, NonZeroU32 cap upper bounds, FORBIDDEN_SHELLS
  github/
    mod.rs                  # (1B.1) Normalized, HTTP-free GitHub REST DTOs only (no reqwest/client/retry/markers yet)
  pr/
    mod.rs                  # (1B.1) PrAdapter trait, reqwest-free PrRuntime, EvidenceRequirements, PrEvidence, report enums
    state.rs                # (1B.1) PrState, PrProviderState, AuthorCooldown, PendingReceipt, AttemptLedgerEntry (TryFrom, unique keys, allowlisted reasons, optional terminal_state)
    compact.rs              # (1B.1) Deterministic 4-step compaction ladder (2,048 B headroom; never deletes pending_dispatches)
    transitions.rs          # (1B.1) Pure, deterministic transition functions covering all 01 §4 rows, resets, adoption, & dry_run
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
  local_adapters.rs         # Subprocess allowlist, placeholders, git_diff, NDJSON, 10 MiB cap, timeout/cancel killpg, run_local, 1B.1 manifest tests
  cli.rs                    # Binary integration tests: exit codes, `--json` envelope, CI/backend guards, `--base`, `status`, `reset`, SIGTERM
  pr_state_transitions.rs   # (1B.1) PrState validation/sanitization, all 01 §4 transition rows, compaction, M0.6 capacity, crash-replay tests
  pr_state_proptest.rs      # (1B.1) Property-based tests for 06 §5 invariants (no double refund, no cascade during uncertainty, cross-PR isolation, dry_run/idempotency)
```

Because local subprocesses run in their own Unix process group (`process_group(0)`), `src/main.rs` registers `SIGINT`/`SIGTERM` handlers (via `tokio::signal`, or Ctrl-C elsewhere) before execution and drops the in-flight future on termination so `ProcessGroupGuard` kills the active process group before exiting (`130`/`143`). Networked M1B modules (`src/github/{client,retry}.rs`, `GitHubError`, `GithubActionsVarStore`, `dispatch.rs`, `reconcile.rs`, `probe_helpers.rs`, `duration.rs`, `coderabbit.rs`, `greptile.rs`), remote CLI subcommands/flags (`dispatch`, `reconcile`, `init`, `--repo`), and the config compiler (`src/compiler/`, `sync`) belong to later slices (1B.2–1B.6/M3).

## Non-Negotiable Invariants

1. **Toolchain & safety:** Rust Edition `2024`, `rust-version = "1.89"`, and `#![forbid(unsafe_code)]` (also enforced in `Cargo.toml` under `[lints.rust]`). Never use `std::env::set_var` (unsafe in Edition 2024); inject `EnvLookup` instead.
2. **Deterministic collections:** `clippy.toml` disallows `std::collections::HashMap` and `std::collections::HashSet`, and `[lints.clippy]` sets `disallowed_types = "deny"`. Always use `BTreeMap` and `BTreeSet` (mandatory for deterministic serialization in `state` and `compiler`, enforced crate-wide as a fail-closed guardrail).
3. **M1A → M1B dependency isolation (Slice 1B.1):** Slice 1B.1 introduces `src/pr/`, HTTP-free DTOs in `src/github/mod.rs`, and `proptest = "1"` under `[dev-dependencies]` only, while keeping the crate completely free of `reqwest`, `wiremock`, `serde-saphyr`, `similar`, and `sha2` (and `serde_json` without `preserve_order`). `reqwest` and `wiremock` enter in Slice 1B.2; `serde-saphyr`/`similar`/`sha2` enter in M3.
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
