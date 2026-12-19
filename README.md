# secondchair

`secondchair` is a **Rust CLI and reusable GitHub Action** (single package with an internal library target) that acts as:

- A **stateful, quota-aware failover router and circuit breaker** across configured AI GitHub PR review bots (CodeRabbit, Greptile, cubic, and Sourcery—written exclusively by GitHub Actions; `M0.1–M0.3` and `M0.8` live verification pending) and local synchronous review CLIs (such as `coderabbit` in `--agent` mode and `claude -p`, configured via trusted user-scoped profiles).
- A **unified config compiler** (Milestone 3 / `v0.2.0`) that compiles one TOML spec (`.secondchair.toml`) into each enabled vendor's native config file with deterministic formatting and `.secondchair/sync.lock` hash verification.

## Problem

Teams and solo maintainers running multiple AI reviewers hit two recurring operational failures:

1. **Silent or noisy quota stalls:** Enabling one bot leaves PRs unreviewed when its rolling hourly, fair-use, or monthly credit limit trips. Enabling several bots simultaneously burns every vendor's quota on every push and floods PR threads with overlapping comments.
2. **Configuration drift:** Every vendor uses a separate config format (`.coderabbit.yaml`, `.greptile/config.json`, `cubic.yaml`, `.sourcery.yaml`, `REVIEW.md`). Keeping ignore globs, native auto-review suppression, verbosity, and custom rules aligned by hand breaks down quickly.

Because neither GitHub nor review vendors provide distributed transactions, `secondchair` treats remote reviews as **at-most-once best-effort with durable pre-submission intent**: it persists a `Submitting` receipt and reserves quota *before* calling a remote vendor, and never auto-cascades while an unresolved submission may still have succeeded.

## Project Status

**Early development — Milestone 1A complete (`v0.1.0-alpha.1`), Milestone 1B offline complete (Slices 1B.1–1B.6; live canary & `M0.1–M0.3` pending), Milestone 2 offline adapters (`cubic` Slice 2.1 & `sourcery` Slice 2.2; `M0.8` pending), and Milestone 3 unified config compiler & `sync` CLI (Slices 3.1–3.2) implemented.**

Currently implemented:
- Crate skeleton (Rust Edition `2024`, MSRV `1.89`, `#![forbid(unsafe_code)]`, `clippy::disallowed_types` for `HashMap`/`HashSet`).
- Validated domain newtypes (`RepoSlug`, `CommitSha`, `PrNumber`, `ProviderName`, `BucketId`, `ResetDay`) and `NonZeroU32` quota-cap bounds (`1..=1_000_000`).
- Two-file TOML-only configuration schemas and trust split:
  - Trusted `UserConfig` (`$XDG_CONFIG_HOME/secondchair/config.toml`, fallback `~/.config/secondchair/config.toml`, Windows `%APPDATA%\secondchair\config.toml`) holding executable local profiles (`coderabbit-cli`, `command`), quota caps, and optional `state_file`.
  - Semi-trusted `RepoConfig` (`.secondchair.toml`) accepting `[local].profiles` profile IDs plus remote PR routing (`[state]`, `[routing]`, `[triggers.dispatch]`, `[[providers]]` for `coderabbit`, `greptile`, `cubic`, and `sourcery`), rejecting executable fields (`argv`, `env_passthrough`, `state_file`), local provider kinds, and symlinks (`api_key_env` in `greptile` accepts env-var names only and is redacted in `Debug`; `cubic` and `sourcery` custom string fields are redacted in `Debug`).
- Shell denylist guardrail for `argv[0]` in local user profiles.
- Shared UTC rolling (`1h`/`7d`) and monthly (`reset_day` `1..=28`) quota math with checked arithmetic, `LocalState` keyed by `BucketId`, and `FileLocalStore` (sidecar `File::lock` via `spawn_blocking`, atomic rename, unique reservations, and dead-PID/expiry orphan sweeps).
- Local subprocess runner (`env_clear()` allowlist, single-pass placeholders, bounded `git diff` stdin, `10 MiB` per-stream output caps, Unix process-group `SIGKILL` teardown), `coderabbit-cli` (`--agent` NDJSON) adapter, `command` adapter, and `run_local()` failover cascade.
- Remote PR routing engine: pure `PrState` / 4-step compaction / transition functions, dual-token GitHub REST client (`GITHUB_TOKEN` read + `SECONDCHAIR_GITHUB_TOKEN` write), `GithubActionsVarStore` with exclusive-CI-writer guard, `secondchair:v1` markers and anchored `probe_helpers`, `dispatch` (durable `Submitting` protocol), `reconcile`, `coderabbit` (comment-only), `greptile` (REST API v1), `cubic` (comment-only, provisional `M0.8` defaults/templates), and `sourcery` (comment-only, `commit_statuses` without `check_runs`, provisional `M0.8` defaults/templates) adapters, and read-only native auto-review detector (`src/config/detect.rs`).
- Unified config compiler (Slices 3.1–3.2, unconditional): additive optional `.secondchair.toml` sections (`[review]`, `[[review.rules]]`, `[triggers.vendor_native]`, `[sync]`, `[overrides]`), `VendorConfigKind` deduplication (including `coderabbit` + `coderabbit-cli` collapse and `claude` profile detection), recursive `BTreeMap`-backed deep-merge, deterministic kebab-case rule-ID derivation (`<= 63` chars with `-2`/`-3` collision suffixes), deterministic emitters (`serde-saphyr` `serialize`-only, `similar` unified diffs) for `.coderabbit.yaml`, `.greptile/config.json`, `cubic.yaml`, `.sourcery.yaml`, and `REVIEW.md` (never touching `CLAUDE.md`), `.secondchair/sync.lock` overwrite/symlink-safe staged atomic writes (`0644`, manifest-last, exclusive `create_new` backups, digest-checked pruning, and read-only drift checks), `secondchair sync`, and the `secondchair init` sync hook.
- CLI binary (`secondchair run`, `status [--repo]`, `reset [--repo]`, `dispatch`, `reconcile`, `init`, `sync`), command/backend/CI compatibility guards, uniform `--json` envelope on `stdout`, stderr-only `tracing`, and `SIGINT`/`SIGTERM` (Unix, terminating active child process groups) or Ctrl-C (non-Unix, terminating the direct child process) shutdown handling.

Not yet completed: live sandbox canary validation for `v0.1.0` (`M0.1–M0.3`, `M0.5–M0.7`) and live `M0.8` fixture capture for `cubic` and `sourcery` (before `v0.1.1`). See [`docs/design/06-roadmap-and-verification.md`](docs/design/06-roadmap-and-verification.md) for the full roadmap.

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
- **CI guard:** `secondchair run` rejects `GITHUB_ACTIONS=true` and `--state-backend github_actions_var` with exit code `2`. Remote state writes (`dispatch`, `reconcile`, `reset --repo`) require `GITHUB_ACTIONS=true` (except `--dry-run` on `dispatch` and `reconcile`) and reject `--state-backend file` with exit code `2`.
- **Exit codes:** `0` success (including `dispatch` `AllExhausted` by default, `sync --check` clean, and `sync.enabled = false`) · `1` runtime/state/sync I/O, render/lockfile error, conflict, `BudgetExceeded`, or partial `reconcile` batch failure · `2` usage/validation/config error (including `ToneInstructionsTooLong` and unsupported `sync.coderabbit_schema_version`), disallowed backend or CI invocation, unresolvable `--base`, or local severity gate failure (`GateFailed`) · `3` overwrite, unmanaged/hand-edited file, or symlink refusal (`init` / `sync`) · `4` `sync --check` drift or missing target · `5` auth/permission error or missing required GitHub token · `6` all profiles/providers exhausted (`run`, or `dispatch --fail-on-exhausted`) · `7` all attempted providers failed · `130`/`143` interrupted by `SIGINT` (or Ctrl-C) / `SIGTERM`.

## Remote PR Routing & CI Setup (`v0.1` — `M0.1–M0.3` Verification Pending)

> **Note:** Live Milestone 0 vendor checks (`M0.1–M0.3` in [`05-adrs-and-open-questions.md`](docs/design/05-adrs-and-open-questions.md)) are still **`UNVERIFIED`**. CodeRabbit check/comment templates and Greptile HTTP `403` / `FAILED` / repository-lookup shapes are provisional until the Slice 1B.6 live sandbox canary completes.

### 1. Initialize starter files

```bash
# Writes .secondchair.toml and .github/workflows/secondchair.yml (mode 0644; refuses overwrite or symlinks with exit 3)
secondchair init
secondchair init --no-workflow # writes .secondchair.toml only
secondchair init --force       # stages & syncs both files before replacing; rolls back config if workflow persist fails
secondchair init --config .secondchair.toml --force # preserves existing repo config and regenerates workflow (disallows --no-workflow)
```

`init` renders `state.variable_name`, enabled bot `login` / `app.slug` JSON allowlists, and required provider secret mappings (`<api_key_env>: ${{ secrets.<api_key_env> }}`) from the starter config (or from `--config <path>` without modifying it; rejects `--config` targeting `.github/workflows/secondchair.yml` or a `sync` output with exit `2` and symlinked `--config` with exit `3`). When `sync.enabled` is `true` (the default), `init` also pre-flights and runs `sync` (forwarding `--force` only and honoring `sync.backup_on_force`; set `[sync] enabled = false` to skip `sync` during `init`). It stages, `chmod 0644`s, and `fsync`s its outputs before replacing either destination (backing up `.secondchair.toml` when replacing under `--force`; if restoration also fails, it retains the backup on disk and reports its path and both errors with exit `1`, and on non-Unix reports a partial initialization error if a newly created config cannot be safely rolled back). Because `init` uses pure `std` without dirfd-anchored `openat`/`renameat`, run it only in trusted checkouts. It runs the read-only native auto-review detector after `sync` so warnings reflect only settings that remain active (e.g., `sync.enabled = false`, explicit `triggers.vendor_native.auto_review = true`, or legacy `greptile.json`). Replace `<owner>/secondchair@v0.1.0` and `actions/checkout@v6` with full commit SHAs before enabling in production.

### 2. Dual-token credentials

GitHub fine-grained PATs cannot call the Checks API (`GET /commits/{ref}/check-runs`), so CI uses two separate tokens:

| Token | Credential | Minimum Repository Permissions | Used For |
| :--- | :--- | :--- | :--- |
| `github-read-token` (`GITHUB_TOKEN`) | Built-in GitHub Actions App token | `contents: read`, `checks: read`, `statuses: read`, `pull-requests: read`, `issues: read` | All GitHub `GET` requests (including Checks API) |
| `github-write-token` (`SECONDCHAIR_GITHUB_TOKEN`) | Fine-grained PAT or GitHub App | `Variables: read and write`, `Issues: read and write` | `GET/POST/PATCH /actions/variables`, `POST /issues/{n}/comments` (and `GET /user` for PAT marker trust) |

If using a GitHub App token for `SECONDCHAIR_GITHUB_TOKEN`, configure `routing.trusted_marker_authors = ["your-app[bot]"]` in `.secondchair.toml` (because `GET /user` returns HTTP `403` for App installation tokens). If enabling Greptile, also add `GREPTILE_API_KEY` (matching `api_key_env`) as a repository secret.

Remote commands only send credentials to the canonical defaults (`https://api.github.com`, `https://api.greptile.com`, and `GREPTILE_API_KEY`) unless explicitly approved in trusted `UserConfig` (loaded from the default user config path or `--user-config`):

```toml
allowed_github_api_origins = ["https://github.internal.example"]

[[allowed_greptile_endpoints]]
origin = "https://greptile.internal.example"
api_key_env = "CORP_GREPTILE_TOKEN"
```

Each Greptile entry binds an exact HTTPS `origin` to its approved `api_key_env` (defaulting to `"GREPTILE_API_KEY"`), so a token approved for an internal origin cannot be sent to `https://api.greptile.com` or vice versa. Reserved env names (`GITHUB_TOKEN`, `SECONDCHAIR_GITHUB_TOKEN`, `GITHUB_*`, `ACTIONS_*`, `RUNNER_*`) are always rejected for `api_key_env`, and trust validation runs before reading tokens or issuing any HTTP request (including `status --repo` and `--dry-run`).

### 3. Remote PR commands

GitHub Actions is the exclusive writer of `SECONDCHAIR_STATE` in `v0.1` (`concurrency: { group: secondchair-state-${{ github.repository }}, cancel-in-progress: false, queue: max }`). Local commands are read-only (`status --repo`, `--dry-run`):

```bash
# Read-only remote status + local native auto-review warnings (requires SECONDCHAIR_GITHUB_TOKEN)
secondchair status --repo owner/repo

# Read-only local previews (requires GITHUB_TOKEN and SECONDCHAIR_GITHUB_TOKEN)
secondchair dispatch --repo owner/repo --pr 42 --dry-run
secondchair reconcile --repo owner/repo --all-pending --dry-run

# Remote mutations run inside GitHub Actions (via workflow_dispatch):
gh workflow run secondchair.yml -R owner/repo -f mode=dispatch -f pr=42
gh workflow run secondchair.yml -R owner/repo -f mode=reconcile-all
gh workflow run secondchair.yml -R owner/repo -f mode=reset -f provider=coderabbit -f clear_pending=true
```

Inside CI (`GITHUB_ACTIONS=true`), `dispatch --repo <r> --pr <n> [--event-action <action>] [--fail-on-exhausted]`, `reconcile --repo <r> (--pr <n> | --sha <sha> | --all-pending)`, and `reset --repo <r> [--provider <name>] [--clear-pending]` persist state via `GithubActionsVarStore`. Passing `--clear-pending` removes matching pending receipts and advances `cleared_before_attempt` only for the cleared provider(s); omitting `--clear-pending` clears breakers only and leaves pending receipts and markers intact.

## Unified Config Compiler (`secondchair sync`)

`secondchair sync` compiles `.secondchair.toml` (plus optional trusted `UserConfig` local profiles, when present at `--user-config` or the default path) into deterministic native config files for each enabled vendor and records SHA-256 digests in `.secondchair/sync.lock`. When the default `UserConfig` is absent (for example in CI), `sync` proceeds with empty local profiles; an explicit missing or invalid `--user-config` exits `2`.

```bash
# Write or update compiled vendor configs and .secondchair/sync.lock
secondchair sync

# Preview unified diffs without writing files or creating directories
secondchair sync --dry-run

# Read-only drift check for CI (0 = clean/disabled, 4 = drift/missing, 3 = unmanaged/edited/symlink)
secondchair sync --check

# Overwrite unmanaged or hand-edited regular files (optionally creating <path>.bak.<unix> backups)
secondchair sync --force
secondchair sync --force --backup

# Delete obsolete managed vendor files whose digests still match .secondchair/sync.lock
secondchair sync --prune
```

| Vendor | Emitted File | Notes |
| :--- | :--- | :--- |
| CodeRabbit (`coderabbit`, `coderabbit-cli`) | `.coderabbit.yaml` | Schema V2 (`sync.coderabbit_schema_version = 2`), `!`-prefixed `path_filters` (no `"**"`), prepended `path: "**"` `review.instructions`, post-merge `tone_instructions <= 250` chars. |
| Greptile (`greptile`) | `.greptile/config.json` | Plain 2-space JSON (no `"$comment"`), inverted `strictness` (`concise` → `3`, `balanced` → `2`, `thorough` → `1`), warns if `rebase = true` without `incremental = true` or if legacy `greptile.json` exists. |
| cubic (`cubic`) | `cubic.yaml` | Schema header, `version: 1`, `reviews.ignore.{files,base_branches}`, `sensitivity`, and `reviews.custom_rules` (supports `include` and `exclude`). |
| Sourcery (`sourcery`) | `.sourcery.yaml` | Quoted `version: "1"`, `ignore`, and `github.ignore_labels`; never emits unsupported `auto_review`/`drafts` keys or free-form rules. |
| Claude (`claude` profile or `claude_review_md = "always"`) | `REVIEW.md` | Deterministic Markdown with `overrides.claude` (`raw` replacement or `prepend`/`append` wrapping); never touches `CLAUDE.md`. |

Set `[sync] enabled = false` to make `sync`, `sync --check`, and `sync --dry-run` exit `0` (`"sync disabled"`) with zero writes and have `init` skip `sync`. `--check` conflicts with `--dry-run`, `--force`, `--backup`, and `--prune`, and `--backup` requires `--force` (exit `2`). `sync` works both locally and inside GitHub Actions (`GITHUB_ACTIONS=true`) and follows `init`'s backend matrix conventions (no state store is accessed).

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
