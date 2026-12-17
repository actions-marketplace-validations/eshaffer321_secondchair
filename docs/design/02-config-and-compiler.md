# 02 — Configuration Schema & Unified Config Compiler

## 1. Config Discovery (TOML-Only in v1)

`secondchair` uses **`.secondchair.toml` exclusively** as its input format in v1 (eliminating YAML parsing attack surface, dual-file conflicts, and `serde-saphyr` until Milestone 3, when `serde-saphyr` is added with `serialize` only to emit YAML vendor files).

1. With `--config <path>`, read and parse that TOML file.
2. Otherwise search the repository root (current working directory, or nearest parent containing `.git` when run locally; in CI, strictly the trusted default-branch sparse checkout) for `.secondchair.toml`.
3. If missing, fail with `ConfigError::NotFound` (exit code `2`) for all commands except `init`.
4. All config structs use `#[serde(deny_unknown_fields)]`. Note: because Serde does not allow combining `#[serde(flatten)]` with `#[serde(deny_unknown_fields)]`, each `ProviderConfig` enum variant embeds its shared fields directly rather than flattening a shared struct.

## 2. Annotated `.secondchair.toml` Example

Sections marked **`[v0.2 / M3]`** are added additively when the unified config compiler ships in Milestone 3 (no `schema_version` bump required; omitted from v0.1 files).

```toml
schema_version = 1

[state]
backend = "auto"                  # "auto" | "file" | "github_actions_var" (resolution in 03 §2)
# file_path = "/custom/state.json" # overrides XDG default ($XDG_STATE_HOME/secondchair/state.json)
variable_name = "SECONDCHAIR_STATE"
max_bytes = 44000                 # 4096..=48000 (safe under GitHub's 48 KB variable limit)
ledger_ttl_days = 30              # also governs derived sticky-provider retention
max_ledger_entries = 200

[routing]
sticky_pr_provider = true         # derived from newest completed attempt_ledger entry for the PR
timeout_seconds = 300             # NoSignalYet -> timeout (calibrate from M0 review latencies)
hard_timeout_seconds = 900        # max elapsed time AFTER first_in_progress_at
timeout_breaker_threshold = 3     # consecutive timeouts before setting a Timeout cooldown
timeout_cooldown_minutes = 30     # cooldown duration when timeout_breaker_threshold is hit
local_timeout_seconds = 300       # default subprocess timeout for `secondchair run`
retry_exhausted = false           # if true, watchdog retries exhausted PRs once a provider is Ready
comment_marker_idempotency = true # scan recent comments for trusted marker if ledger entry missing
trusted_marker_authors = []       # REQUIRED for crash-recovery on GitHub App tokens (e.g. ["my-app[bot]"])
post_exhausted_comment = false    # if true, posts once per (pr, sha) with provider=none
github_api_base_url = "https://api.github.com"
github_api_version = "2026-03-10"
max_github_pages = 5              # 5 * 100 = 500 items per list endpoint per snapshot

[triggers.dispatch]               # secondchair's OWN PR routing triggers (v0.1)
on_open = true
on_synchronize = true
on_reopened = false
on_ready_for_review = true
drafts = false
forks = false                     # opt-in true for public OSS after allowing pull_request_target
ignore_authors = ["dependabot[bot]", "renovate[bot]"]
ignore_labels = ["secondchair-ignore", "no-ai-review"]
include_base_branches = []        # empty = all branches
ignore_base_branches = []

# Ordered list: index 0 = highest priority.
# Parsed via `#[serde(tag = "kind", rename_all = "kebab-case")]` — invalid options are rejected at parse time.

[[providers]]
name = "coderabbit"
kind = "coderabbit"
enabled = true
trigger_mode = "comment"          # optional; "comment" (default) | "api"
breaker_scope = "provider+author" # "provider" (default) | "provider+author" (CodeRabbit meters per author)
cooldown_minutes_fallback = 60
api_base_url = "https://api.coderabbit.ai" # EU: "https://api.eu.coderabbit.ai"
api_key_env = "CODERABBIT_API_KEY"         # env var NAME, never the secret value
preflight_usage = true            # runs GET /v1/usage only if api_key_env is set at runtime

[[providers]]
name = "greptile"
kind = "greptile"
enabled = true
trigger_mode = "api"              # optional; "api" (default) | "comment"
api_base_url = "https://api.greptile.com"
api_key_env = "GREPTILE_API_KEY"
post_comments = true              # sends `"post": true` (Greptile defaults to silent `false`)
monthly_cap = 50                  # per-repo budget (Starter pool is 50 credits/mo org-wide)
credits_per_dispatch = 1          # 1 = base, 3 = plus, 10 = apex
reset_day = 1                     # 1..=28 (UTC)
cooldown_minutes_fallback = 60

[[providers]]
name = "coderabbit-cli"
kind = "coderabbit-cli"           # strictly local-only in v1 (independent bucket from `coderabbit`)
enabled = true
hourly_cap = 3                    # matches verified Free tier default; adjust for paid seats
cooldown_minutes_fallback = 60
argv = ["coderabbit", "review", "--base", "{base}"] # plain text is default in coderabbit 0.9.9

[[providers]]
name = "claude-local"
kind = "command"                  # strictly local-only in v1
enabled = true
cooldown_minutes_fallback = 30
# `-p` disables interactive prompts, so read-only tools must be explicitly allowed and MCP isolated.
# Once M3 (`sync`) creates REVIEW.md, optionally add: "--append-system-prompt-file", "REVIEW.md",
argv = [
  "claude", "-p",
  "--settings", "{\"disableAllHooks\": true}",
  "--strict-mcp-config",
  "--allowedTools", "Read,Grep,Glob,Bash(git diff:*)",
  "--disallowedTools", "Edit,Write",
  "Review the git diff against {base} for correctness and security issues."
]
env_passthrough = ["ANTHROPIC_API_KEY"]

# Secondary PR adapters (Milestone 2 / v0.1.1):
# [[providers]]
# name = "cubic"
# kind = "cubic"                  # comment-only (@cubic-dev-ai review this PR)
# enabled = false
# monthly_cap = 20                # per-repo share of org-wide Starter cap
# reset_day = 1
# cooldown_minutes_fallback = 60
#
# [[providers]]
# name = "sourcery"
# kind = "sourcery"               # comment-only (@sourcery-ai review)
# enabled = false
# status_context = "Sourcery review"
# cooldown_minutes_fallback = 60

# --- [v0.2 / M3] Unified config compiler sections (additive; omitted in v0.1) ---
# ignore = ["dist/**", "target/**", "vendor/**", "**/*.lock", "**/*.min.js"]
#
# [triggers.vendor_native]        # compiled into vendor configs by `sync` (default all false)
# auto_review = false
# incremental = false
# drafts = false
# rebase = false                  # Greptile only
#
# [sync]
# enabled = true
# claude_review_md = "auto"       # "auto" | "always" | "never"
# coderabbit_schema_version = 2
# backup_on_force = false
#
# [review]
# language = "en-US"
# strictness = "balanced"         # "concise" | "balanced" | "strict"
# instructions = "Focus on correctness, concurrency hazards, security boundaries, and missing error handling."
#
# [[review.rules]]
# name = "No unchecked SQL drops"
# instruction = "Flag DROP TABLE or TRUNCATE statements lacking a migration safety comment."
# paths = ["**/*.sql", "migrations/**"]
# exclude = ["tests/fixtures/**"]
# severity = "high"               # "low" | "medium" | "high"
#
# [overrides.coderabbit.reviews]  # ONLY keys in VendorConfigKind accepted:
# collapse_walkthrough = true     # coderabbit | greptile | cubic | sourcery | claude
#
# [overrides.sourcery.github]
# ignore_labels = ["sourcery-ignore", "secondchair-ignore"]
#
# [overrides.claude]
# append = "Never propose edits to generated lockfiles."
```

## 3. Tagged `ProviderConfig` Variants & Defaults

Every variant accepts: `name: ProviderName`, `enabled: bool` (`true`), `cooldown_minutes_fallback: u64` (`60`), `hourly_cap: Option<u32>` (`None`; `Some(3)` for `coderabbit-cli`), `rolling_7d_cap: Option<u32>` (`None`), `monthly_cap: Option<u32>` (`None`), `reset_day: ResetDay` (`1`), `credits_per_dispatch: u32` (`1`), `breaker_scope: BreakerScope` (`provider`), `timeout_seconds: Option<u64>` (`None`).

`trigger_mode` is omitted on single-mode kinds (`cubic`, `sourcery`, `coderabbit-cli`, `command`).

| `kind` | Capabilities | Variant-Specific Optional Fields |
| :--- | :--- | :--- |
| `coderabbit` *(M1B)* | `PullRequest` | `trigger_mode` (`comment` \| `api`, default `comment`), `api_base_url` (`https://api.coderabbit.ai`), `api_key_env` (`CODERABBIT_API_KEY`), `preflight_usage` (`true`), `org_id`, `org_name`, `repository_id` (numeric string override), `mention_command` (`@coderabbitai review`), `bot_login` (`coderabbitai[bot]`), `app_slug` (`coderabbitai`) |
| `greptile` *(M1B)* | `PullRequest` | `trigger_mode` (`api` \| `comment`, default `api`), `api_base_url` (`https://api.greptile.com`), `api_key_env` (`GREPTILE_API_KEY`), `repository_id`, `post_comments` (`true`), `mention_command` (`@greptileai review`), `bot_login` (`greptile-apps[bot]`), `app_slug` (`greptile-apps`) |
| `cubic` *(M2)* | `PullRequest` | `mention_command` (`@cubic-dev-ai review this PR`), `bot_login` (`cubic-dev-ai[bot]`), `app_slug` (`cubic-dev-ai`) |
| `sourcery` *(M2)* | `PullRequest` | `mention_command` (`@sourcery-ai review`), `bot_login` (`sourcery-ai[bot]`), `status_context` (`Sourcery review`) |
| `coderabbit-cli` *(M1A)* | `LocalWorktree` | `argv` (default `["coderabbit", "review", "--base", "{base}"]`), `api_key_env` (`CODERABBIT_API_KEY`), `rate_limit_exit_codes` (`[]`), `rate_limit_patterns` (`[]`) |
| `command` *(M1A)* | `LocalWorktree` | `argv` (**required**, non-empty), `env_passthrough` (`[]`), `rate_limit_exit_codes` (`[]`), `rate_limit_patterns` (`[]`) |

## 4. Field & Cross-Field Validation Rules

| Field / Rule | Constraint | Failure |
| :--- | :--- | :--- |
| `schema_version` | Must be `1` | `ValidationError` (exit `2`) |
| `state.variable_name` | `^[A-Z_][A-Z0-9_]*$`, must not start with `GITHUB_` | `ValidationError` (exit `2`) |
| `state.max_bytes` | `4096..=48000` (fits both 48,000 B decimal and 49,152 B binary) | `ValidationError` (exit `2`) |
| `routing.timeout_seconds` | `>= 30` | `ValidationError` (exit `2`) |
| `routing.hard_timeout_seconds` | `>= 60` and `>= routing.timeout_seconds` and `<= 7200` | `ValidationError` (exit `2`) |
| `routing.timeout_breaker_threshold` | `>= 1` | `ValidationError` (exit `2`) |
| `routing.timeout_cooldown_minutes` | `>= 1` | `ValidationError` (exit `2`) |
| `routing.github_api_base_url` | Valid `https://` URL (no embedded userinfo/query/fragment) | `ValidationError` (exit `2`) |
| `routing.max_github_pages` | `1..=50` | `ValidationError` (exit `2`) |
| `providers` | `>= 1` entry; unique `ProviderName` (`^[a-z0-9][a-z0-9_-]{0,62}$`, excluding `"none"`) | `ValidationError` (exit `2`) |
| `providers[].reset_day` | `1..=28` (`ResetDay`) | `ValidationError::InvalidResetDay` |
| `providers[].cooldown_minutes_fallback` / `credits_per_dispatch` | `>= 1` | `ValidationError` (exit `2`) |
| `providers[].timeout_seconds` | `>= 30` and `<= routing.hard_timeout_seconds` (PR); `>= 10` (local) | `ValidationError` (exit `2`) |
| `providers[].api_key_env` | `^[A-Z_][A-Z0-9_]*$` (catches accidentally pasted keys containing `-`, spaces, or `=`) | `ValidationError` (exit `2`) |
| `providers[].api_base_url` | Valid `https://` URL (no userinfo/query/fragment) | `ValidationError` (exit `2`) |
| `providers[].argv` | Non-empty; `argv[0]` basename (ASCII lowercase) must **not** be in `{sh, bash, zsh, dash, fish, ksh, ash, csh, tcsh, cmd, cmd.exe, powershell, pwsh}` | `ValidationError::ShellCommandForbidden` |
| *(M3)* `sync.coderabbit_schema_version` | Must be `2` | `ValidationError` (exit `2`) |
| *(M3)* `overrides` | Keys strictly `VendorConfigKind`; values must be tables; TOML native `Datetime` rejected (use quoted ISO8601 strings) | Parse / `ValidationError` (exit `2`) |
| *(M3)* `overrides.claude` | Only `prepend`, `append`, or `raw` (strings); `raw` mutually exclusive with `prepend`/`append` | `ValidationError` (exit `2`) |

## 5. v0.1 Native Auto-Review Detection (`src/config/detect.rs`)

Because `secondchair sync` ships in `v0.2.0`, v0.1 users would otherwise get both a vendor's native auto-review and `secondchair`'s `@mention` on every push. During `init` and `status` in v0.1, `secondchair` inspects existing repo-root files (read-only) and prints a warning with the exact key to disable if native auto-review is active:

- `.coderabbit.yaml` (lightweight line/key scan in v0.1, full parser unnecessary): warn if `reviews.auto_review.enabled` is missing or not `false`.
- `.greptile/config.json` (and legacy `greptile.json`): parse JSON; warn if `autoReview` is missing or non-empty (should be `[]`).
- `cubic.yaml` *(when `cubic` enabled)*: warn if `reviews.enabled` is missing or not `false`.
- `sourcery` *(when `sourcery` enabled)*: remind operator to disable auto-review in the Sourcery dashboard.

## 6. Unified Config Compiler (Milestone 3 / `v0.2.0`)

### 6.1 Trigger Separation & Deep-Merge

* `[triggers.dispatch]` governs `secondchair dispatch` (`--event-action` skips when the matching flag is `false`; manual invocation without `--event-action` runs subject to `drafts`, `forks`, `ignore_authors`, `ignore_labels`, and branch filters).
* `[triggers.vendor_native]` controls what `sync` emits into vendor configs (default all `false`). If any `vendor_native` flag is `true` alongside an enabled PR provider of that vendor, `sync` emits a non-fatal warning.
* `compiler::vendor_config_kind(provider, sync) -> Option<VendorConfigKind>` deduplicates **enabled** providers into a `BTreeSet<VendorConfigKind>` (`coderabbit` + `coderabbit-cli` → one `CodeRabbit`; `command` → `Claude` when `claude_review_md == "auto"` and `argv[0]` basename is `claude`/`claude.exe`, or `"always"`).
* Deep-merge of `[overrides.<vendor>]` onto the emitter's base `serde_json::Value::Object` (`BTreeMap`-backed): objects merge recursively; scalars, arrays, and `null` **replace** outright (`null` is preserved, not deleted).

### 6.2 Per-Vendor Compilation Mapping Tables

#### CodeRabbit — `.coderabbit.yaml` (Schema V2)
```yaml
# yaml-language-server: $schema=https://coderabbit.ai/integrations/schema.v2.json
# GENERATED BY secondchair sync — DO NOT EDIT. Source: .secondchair.toml
```

| `secondchair` Source | `.coderabbit.yaml` Target | Notes |
| :--- | :--- | :--- |
| `review.language` | `language` | Passed through (e.g., `"en-US"`). |
| `triggers.vendor_native.*` | `reviews.auto_review.{enabled, auto_incremental_review, drafts}` | All default `false`; `@coderabbitai review` stays active. |
| `ignore` | `reviews.path_filters` | Each `<glob>` emitted as `"!<glob>"` (warn & pass through once if already prefixed with `!`). **Never** add `"**"`: CodeRabbit treats any non-negated pattern as an allowlist. |
| `review.strictness` | `reviews.profile` + `tone_instructions` | `concise` → `profile: "chill"` + `tone_instructions: "Keep review feedback concise and focus only on high-signal issues."` *(69 chars, well under V2's 250-char `maxLength`)*; `balanced` → `"chill"`; `strict` → `"assertive"`. *(CodeRabbit V2 also accepts `"quiet"` via override.)* |
| `review.instructions` | `reviews.path_instructions` (`path: "**"`) | **Not** `tone_instructions` (which enforces `maxLength: 250` in `schema.v2.json`). Prepended as the first `path_instructions` entry when non-empty. |
| `review.rules` | `reviews.path_instructions` | One `{ path, instructions }` per item in `rule.paths` (default `"**"` if empty), formatted `"[<severity>] <name>: <instruction>"`. Warn when `rule.exclude` is set (unsupported per-entry in V2). |
| *(validation)* `tone_instructions` | *(post-merge check)* | Reject final merged `tone_instructions.chars().count() > 250` (`ValidationError::ToneInstructionsTooLong`). |

#### Greptile — `.greptile/config.json`
No `"$comment"` hack is injected; ownership is tracked by `.secondchair/sync.lock` (Section 6.4).

| `secondchair` Source | `.greptile/config.json` Target | Notes |
| :--- | :--- | :--- |
| `triggers.vendor_native` | `autoReview` | `[]` if `!auto_review`; else `["open"]`, plus `"push"` if `incremental`, plus `"rebase"` if `rebase`. |
| `ignore` | `ignorePatterns` | Joined with `"\n"` (`.gitignore` syntax). Omitted if empty. |
| `review.strictness` | `strictness` | `concise` → `1`, `balanced` → `2`, `strict` → `3`. |
| `review.instructions` | `instructions` | Trimmed string; omitted if empty. |
| `review.rules` | `rules` | `[{ id, rule, scope?, severity, enabled: true }]`. Deterministic kebab-case `id` (`-2`, `-3` on collision). Warn if `rule.exclude` is set. |

Warn if legacy root `greptile.json` exists alongside `.greptile/config.json` (`.greptile/` takes precedence; never deleted).

#### cubic — `cubic.yaml`
```yaml
# yaml-language-server: $schema=https://cubic.dev/schema/cubic-repository-config.schema.json
# GENERATED BY secondchair sync — DO NOT EDIT. Source: .secondchair.toml
```

| `secondchair` Source | `cubic.yaml` Target | Notes |
| :--- | :--- | :--- |
| *(constant)* | `version: 1` | Required. |
| `triggers.vendor_native.*` | `reviews.{enabled, incremental_commits, check_drafts}` | All default `false`; `@cubic-dev-ai review this PR` stays active. |
| `ignore` | `reviews.ignore.files` | **Nested object**, not a flat array. Omitted when empty. |
| `triggers.dispatch.ignore_base_branches` | `reviews.ignore.base_branches` | Omitted when empty. |
| `review.strictness` | `reviews.sensitivity` | `concise` → `"low"`, `balanced` → `"medium"`, `strict` → `"high"`. |
| `review.instructions` | `reviews.custom_instructions` | Trimmed; omitted if empty. |
| `review.rules` | `custom_rules` | `[{ name, description, include?, exclude? }]` *(confirm exact key names against `cubic-repository-config.schema.json` in M0/M2)*. |

#### Sourcery — `.sourcery.yaml`
```yaml
# GENERATED BY secondchair sync — DO NOT EDIT. Source: .secondchair.toml
```

* Emits `version: "1"`, `ignore`, `github.ignore_labels` (when non-empty), and merges `[overrides.sourcery]` (`github.labels`, `rule_settings`, etc.).
* **Never** invents unsupported `auto_review`/`drafts` keys (dashboard-only) or free-form rules (warn when `review.rules` is non-empty).

#### Claude — `REVIEW.md`
```markdown
<!-- GENERATED BY secondchair sync — DO NOT EDIT. Source: .secondchair.toml -->
```

* Renders deterministic Markdown sections (`# Code Review Guidelines`, `## Strictness`, `## General Instructions`, `## Ignored Paths`, `## Rules`). Applies `[overrides.claude]` (`raw`, or `prepend`/`append`). **Never** creates or touches `CLAUDE.md`.

### 6.3 Determinism Rules

1. Sorted keys (`serde_json` `BTreeMap`, `preserve_order` disabled); caller array order preserved (`ignore`, `rules`, `providers`).
2. No timestamps or tool versions in output.
3. LF (`\n`) line endings, 2-space indent, single trailing `\n`.
4. Deterministic kebab-case rule IDs (lowercase ASCII, non-`[a-z0-9]` runs → `-`, fallback `"rule"`, `-2`/`-3` collision suffix; reject duplicate explicit `rule.id`).

### 6.4 Overwrite Safety via `.secondchair/sync.lock`, `--dry-run` & `--check`

Ownership is tracked uniformly for **all 5 targets** (YAML, JSON, and Markdown) in a single deterministic, committed JSON manifest **`.secondchair/sync.lock`** mapping relative repo path → `sha256:<hex>` of the exact bytes `secondchair sync` last wrote:

```json
{
  "schema_version": 1,
  "files": {
    ".coderabbit.yaml": "sha256:...",
    ".greptile/config.json": "sha256:..."
  }
}
```

* **Why a hash manifest instead of comment-header detection:** Works identically for JSON (no `"$comment"` field), catches hand-edits made *below* an intact header, and eliminates per-format header parsing. YAML/MD files still include human-readable `DO NOT EDIT` comments.
* **All-or-nothing pre-check:** Before writing *any* file, for each target `P` that exists on disk, hash `P` and compare against `.secondchair/sync.lock`:
  * Missing from `.secondchair/sync.lock` or digest mismatch (and `--force` not set) → abort with `SyncError::OverwriteRefused { path: P }` (exit `3`); zero files written.
  * With `--force`: overwrite `P` (and update `.secondchair/sync.lock`). If `--backup` or `[sync].backup_on_force = true`, copy original `P` to `<P>.bak.<unix>` using `OpenOptions::new().write(true).create_new(true)`, retrying `<P>.bak.<unix>.1`, `.2`, … on `ErrorKind::AlreadyExists` so no prior backup is ever overwritten.
* **`--dry-run`:** Prints unified diffs via `similar` (and flags unmanaged/modified files) with zero filesystem writes.
* **`--check`:** Read-only CI drift gate. Exit `0` iff every target (and `.secondchair/sync.lock`) is byte-identical; exit `4` (`DriftDetected`) if missing/drifted; exit `3` if an unmanaged/hand-edited file occupies a target path.
