# secondchair

`secondchair` is a **Rust CLI and reusable GitHub Action** (single package with an internal library target) that acts as:

- A **stateful, quota-aware failover router and circuit breaker** across configured AI GitHub PR review bots (CodeRabbit, Greptile, and later cubic and Sourcery—written exclusively by GitHub Actions) and local synchronous review CLIs (such as `coderabbit` in `--agent` mode and `claude -p`, configured via trusted user-scoped profiles).
- A **unified config compiler** (Milestone 3 / `v0.2.0`) that compiles one TOML spec (`.secondchair.toml`) into each enabled vendor's native config file with deterministic formatting and `.secondchair/sync.lock` hash verification.

## Problem

Teams and solo maintainers running multiple AI reviewers hit two recurring operational failures:

1. **Silent or noisy quota stalls:** Enabling one bot leaves PRs unreviewed when its rolling hourly, fair-use, or monthly credit limit trips. Enabling several bots simultaneously burns every vendor's quota on every push and floods PR threads with overlapping comments.
2. **Configuration drift:** Every vendor uses a separate config format (`.coderabbit.yaml`, `.greptile/config.json`, `cubic.yaml`, `.sourcery.yaml`, `REVIEW.md`). Keeping ignore globs, native auto-review suppression, verbosity, and custom rules aligned by hand breaks down quickly.

Because neither GitHub nor review vendors provide distributed transactions, `secondchair` treats remote reviews as **at-most-once best-effort with durable pre-submission intent**: it persists a `Submitting` receipt and reserves quota *before* calling a remote vendor, and never auto-cascades while an unresolved submission may still have succeeded.

## Project Status

**Early development — Milestone 1A complete (Slices 1A.1–1A.4, `v0.1.0-alpha.1`).**

Currently implemented:
- Crate skeleton (Rust Edition `2024`, MSRV `1.89`, `#![forbid(unsafe_code)]`, `clippy::disallowed_types` for `HashMap`/`HashSet`).
- Validated domain newtypes (`RepoSlug`, `CommitSha`, `PrNumber`, `ProviderName`, `BucketId`, `ResetDay`) and `NonZeroU32` quota-cap bounds (`1..=1_000_000`).
- Two-file TOML-only configuration schemas and trust split:
  - Trusted `UserConfig` (`$XDG_CONFIG_HOME/secondchair/config.toml`, fallback `~/.config/secondchair/config.toml`, Windows `%APPDATA%\secondchair\config.toml`) holding executable local profiles (`coderabbit-cli`, `command`), quota caps, and optional `state_file`.
  - Semi-trusted `RepoConfig` (`.secondchair.toml`) accepting only `[local].profiles` profile IDs in M1A and rejecting executable fields (`argv`, `env_passthrough`, `api_key_env`, `state_file`) and symlinks.
- Shell denylist guardrail for `argv[0]` in local user profiles.
- Shared UTC rolling (`1h`/`7d`) and monthly (`reset_day` `1..=28`) quota math with checked arithmetic, `LocalState` keyed by `BucketId`, and `FileLocalStore` (sidecar `File::lock` via `spawn_blocking`, atomic rename, unique reservations, and dead-PID/expiry orphan sweeps).
- Local subprocess runner (`env_clear()` allowlist, single-pass placeholders, bounded `git diff` stdin, `10 MiB` per-stream output caps, Unix process-group `SIGKILL` teardown), `coderabbit-cli` (`--agent` NDJSON) adapter, `command` adapter, and `run_local()` failover cascade.
- Local CLI binary (`secondchair run`, `secondchair status`, `secondchair reset`), command/backend compatibility guards, uniform `--json` envelope on `stdout`, stderr-only `tracing`, and `SIGINT`/`SIGTERM` (Unix, terminating active child process groups) or Ctrl-C (non-Unix, terminating the direct child process) shutdown handling.

Not yet implemented: PR routing engine, GitHub Actions variable store, `status --repo`, `dispatch`, `reconcile`, `reset --repo`, `init`, and GitHub Action (Milestone 1B), secondary PR adapters (Milestone 2), and the `sync` config compiler (Milestone 3). See [`docs/design/06-roadmap-and-verification.md`](docs/design/06-roadmap-and-verification.md) for the full roadmap.

## Local Quickstart

Requires Rust `1.89+` (Edition `2024`).

### 1. Build the CLI

```bash
cargo build --release --locked
# or install into ~/.cargo/bin:
cargo install --path . --locked
```

### 2. Create your trusted user config

Executable profiles live strictly in your user-scoped config (`$XDG_CONFIG_HOME/secondchair/config.toml`, fallback `~/.config/secondchair/config.toml`; Windows `%APPDATA%\secondchair\config.toml`). Restrict permissions to `0600`:

```bash
mkdir -p ~/.config/secondchair
chmod 700 ~/.config/secondchair
```

```toml
# ~/.config/secondchair/config.toml
schema_version = 1
default_order = ["coderabbit-cli", "claude"]
# state_file = "/custom/path/local-state.json" # optional absolute path override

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
```

```bash
chmod 600 ~/.config/secondchair/config.toml
```

### 3. Optional repository override (`.secondchair.toml`)

`secondchair run` works with no `.secondchair.toml` (using `default_order`). To choose a repo-specific subset or order of profile IDs already defined in your user config, add a non-symlink `.secondchair.toml` at the repository root:

```toml
schema_version = 1

[local]
profiles = ["coderabbit-cli", "claude"]
```

`.secondchair.toml` can never define `argv`, `env_passthrough`, `api_key_env`, or `state_file`; unknown profile IDs exit `2`.

### 4. Run, inspect, and reset

```bash
# Preview which profile would run without writing state or spawning a subprocess
secondchair run --dry-run

# Run the local failover cascade (default --base: origin/HEAD -> main -> master)
secondchair run
secondchair run --base main

# Inspect local quota buckets, cooldowns, and active reservations (read-only)
secondchair status

# Clear cooldowns (optionally scoped to one bucket and/or removing active reservations)
secondchair reset
secondchair reset --bucket coderabbit-cli --clear-reservations
```

Useful global flags: `--config <path>`, `--user-config <path>`, `--state-file <path>`, `--state-backend <auto|file|github_actions_var>`, `--json`, `--verbose` (`-v` / `-vv`), and `--quiet` (`-q`).

- **State location:** Defaults to `$XDG_STATE_HOME/secondchair/local-state.json` (fallback `~/.local/state/secondchair/local-state.json`; Windows `%LOCALAPPDATA%\secondchair\local-state.json`), overridden by user config `state_file` (must be absolute and name a file) and then `--state-file` (`~` is not expanded).
- **JSON output & logs:** `--json` emits a single JSON object `{ schema_version, command, ok, timestamp, data, warnings, error }` on `stdout` (`schema_version = 1`) on both success and failure (`--help` and `--version` remain plain text and exit `0`). All `tracing` logs (controlled via `-v`/`-q` and `RUST_LOG`) are written strictly to `stderr`.
- **CI guard:** `secondchair run` rejects `GITHUB_ACTIONS=true` and `--state-backend github_actions_var` with exit code `2` (local `status` and `reset` also reject `github_actions_var` in `v0.1.0-alpha.1`).
- **Exit codes:** `0` success · `1` runtime/state I/O or corrupt state · `2` usage/validation/config error, disallowed backend or CI invocation, unresolvable `--base`, or local severity gate failure (`GateFailed`) · `6` all profiles exhausted or in cooldown · `7` all attempted profiles failed · `130`/`143` interrupted by `SIGINT` (or Ctrl-C) / `SIGTERM` (`5` is reserved for auth/permission errors).

## Explicit Non-Goals

`secondchair` will **not**:

1. Run as a hosted SaaS service, webhook HTTP daemon, or persistent database server.
2. Support GitLab, Bitbucket, Gitea, Forgejo, or non-GitHub forges in v1.
3. Ship a web dashboard, billing UI, SaaS analytics, or outbound telemetry.
4. Merge, deduplicate, suppress, rank, or rewrite inline review comments across vendors, or aggregate SARIF reports.
5. Rotate across multiple accounts, pool credentials, forge identities, or circumvent vendor Terms of Service.
6. Silently overwrite user-authored files—especially `CLAUDE.md` or vendor configs differing from `.secondchair/sync.lock`.
7. Allow a repository's `.secondchair.toml` to execute arbitrary binaries or read arbitrary environment variables on a developer's machine (executable profiles live strictly in user-scoped config).
8. Check out or execute PR head code in CI, or allow concurrent direct remote-state writes from developer laptops in v0.1 (GitHub Actions is the exclusive writer of `SECONDCHAIR_STATE`).
9. Block/sleep inside a GitHub Actions job waiting for an asynchronous review to finish.
10. Automatically switch to paid over-limit credit modes (e.g., never passes `--use-credits` unless the user puts it in their own config).
11. Ship YAML config *input*, prebuilt Windows binaries, org-wide variable state, automatic watchdog retries of exhausted PRs, or a stable third-party Rust library API in v0.1.
12. Act as a merge-blocking required-review check via `--fail-on-exhausted` (an accepted dispatch can still fail asynchronously later).

## Development

Requires Rust `1.89+` (Edition `2024`).

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Design Documentation

- [`00-overview.md`](docs/design/00-overview.md) — Overview, positioning, and scope
- [`01-architecture-and-contracts.md`](docs/design/01-architecture-and-contracts.md) — Architecture, dependencies, and internal contracts
- [`02-config-and-compiler.md`](docs/design/02-config-and-compiler.md) — Configuration schema and unified config compiler
- [`03-state-concurrency-and-security.md`](docs/design/03-state-concurrency-and-security.md) — State, concurrency, quota math, and security
- [`04-adapters-cli-and-actions.md`](docs/design/04-adapters-cli-and-actions.md) — Adapters, CLI, GitHub Actions, and distribution
- [`05-adrs-and-open-questions.md`](docs/design/05-adrs-and-open-questions.md) — ADRs, design forks, and live verification ledger
- [`06-roadmap-and-verification.md`](docs/design/06-roadmap-and-verification.md) — Roadmap, slices, and verification plan
