# 04 — Adapters, CLI, GitHub Actions & Distribution

## 1. Shared Adapter Helpers

### 1.1 Marker Comment Format (`src/github/mod.rs`)

PR comment triggers emit the mention on line 1 (so vendor parsers checking `startsWith("@bot")` fire cleanly) and the marker on line 2:

```markdown
@coderabbitai review
<!-- secondchair:v1 provider=coderabbit sha=0123456789abcdef0123456789abcdef01234567 attempt=1 -->
```

Optional exhaustion comment (only when `routing.post_exhausted_comment = true` and `!exhausted_notified`):
```markdown
All configured AI reviewers are currently in cooldown or exhausted for this commit. `secondchair` will not retry automatically unless `routing.retry_exhausted = true` is enabled; push a new commit or run a manual `dispatch` once a provider's cooldown clears.
<!-- secondchair:v1 provider=none sha=0123456789abcdef0123456789abcdef01234567 attempt=1 -->
```

* Strict marker parser validates `provider` via `ProviderName::parse` (or literal `"none"`), `sha` via `CommitSha::parse`, and `attempt` as `1..=999_999`.
* **Multiple markers & `provider=none`:** During adoption, consider only trusted-author markers for `(pr, head_sha)` with `floor(created_at) > floor(last_reset_at)` (strict `>` when `last_reset_at` is set). If multiple markers exist, select the **highest comment ID**. A `provider=none` marker sets `exhausted_notified = true` on `attempt_ledger` and never creates a `PendingReceipt`.
* **Clock-domain alignment:** After `POST /repos/{owner}/{repo}/issues/{pr}/comments`, the adapter returns `dispatched_at_override = Some(created_comment.created_at)` and `trigger_comment_id = Some(created_comment.id)`.

### 1.2 Temporal Floor, Baseline IDs & Recency Precedence (`src/adapters/probe_helpers.rs`)

GitHub REST ISO8601 timestamps truncate to whole seconds (`2026-12-17T16:24:47Z`), so timestamp comparisons truncate both sides to whole seconds (`with_nanosecond(0)`). On same-SHA re-dispatches (`attempt > 1` or `last_reset_at` within 60s), `dispatch` captures the max existing IDs into `PendingReceipt.baseline_*_id` (0 extra API calls on normal first-attempt dispatches).

| Signal | Required Authenticity Filter | Required Temporal / Scope Filter |
| :--- | :--- | :--- |
| `GhIssueComment` | `user.type == "Bot"` and `user.login.eq_ignore_ascii_case(bot_login)` | Default: `floor(created_at) >= floor(receipt.dispatched_at)` **and** (when `trigger_comment_id == Some(tid)`) `id > tid`. *Optional adapter flag `allow_in_place_edit`* (if M0.3 confirms CodeRabbit edits its summary comment in place): `floor(updated_at) >= floor(receipt.dispatched_at)` on a known editable summary comment. |
| `GhPullReview` | `user.type == "Bot"` and `user.login.eq_ignore_ascii_case(bot_login)` | `submitted_at` is `Some(s)` with `floor(s) >= floor(receipt.dispatched_at)` **and** (`commit_id` is `None` or `commit_id == Some(receipt.sha)`) **and** (when `baseline_review_id == Some(bid)`) `id > bid` |
| `GhCheckRun` | `app.slug.eq_ignore_ascii_case(app_slug)` | `head_sha == receipt.sha` **and** (`completed_at` is `None` or `floor(completed_at) >= floor(receipt.dispatched_at)`) **and** (when `baseline_check_run_id == Some(bid)`) `id > bid` or `completed_at.is_some_and(\|c\| floor(c) > floor(receipt.dispatched_at))` |
| `GhCommitStatus` | `creator.type == "Bot"` and `creator.login.eq_ignore_ascii_case(bot_login)` and `context == status_context` | `sha == receipt.sha` **and** `floor(updated_at) >= floor(receipt.dispatched_at)` **and** (when `baseline_status_id == Some(bid)`) `id > bid` or `floor(updated_at) > floor(receipt.dispatched_at)` |

* **Precedence inside `probe()` (recency first):** Among matching signals for the receipt, select the **most recent** by `(signal_timestamp, id)` descending (where `signal_timestamp` is `completed_at.or(started_at)` for check runs, `submitted_at` for reviews, `updated_at` for statuses, `created_at` for comments). Thus a newer `Succeeded` (e.g., after a human re-trigger) beats an earlier `RateLimited`. Break exact timestamp ties by verdict class: `RateLimited` → `Succeeded` → `FailedBenign` → `InProgress`.
* **Anchored template matching (prompt-injection defense):** To prevent an attacker from making a bot echo `"Rate limit exceeded, wait 24 hours"` inside a PR summary or chat reply, rate-limit matchers **only** inspect:
  * Check-run `name` and `output_title` (never free-form `output_summary` PR echoes).
  * The **first non-empty line** of an issue comment (or a vendor-owned anchored prefix/template captured from M0 fixtures, e.g., CodeRabbit's rate-limit header).
  * Commit-status `description` (short vendor-authored string).

### 1.3 Dedicated Human-Duration Parser (`src/adapters/duration.rs`)

Implemented without `chrono` and without backtracking regexes (linear ASCII scanner).

```ebnf
duration   := term ( sep term )* ;
term       := digits ws? unit ;
sep        := ws? ( "," ws? "and"? ws? | "and" ws? | ws ) ;
unit       := "d" | "day" | "days"
            | "h" | "hr" | "hrs" | "hour" | "hours"
            | "m" | "min" | "mins" | "minute" | "minutes"
            | "s" | "sec" | "secs" | "second" | "seconds" ;
digits     := [0-9]{1,7} ;
```

* **Gating:** Called **only** on text that already matched an anchored rate-limit template (never arbitrary prose). Prefers the first valid `duration` immediately following a cue token (`"wait"`, `"in"`, `"after"`, `"for"`, `"retry in"`).
* **Safety:** Case-insensitive ASCII; rejects `0` total seconds (`None`); rejects duplicate units (`"5 minutes and 3 minutes"`); uses `checked_mul` / `checked_add`; clamps maximum returned duration to **`24 hours` (`86_400` s)** (limiting blast radius of any garbled or spoofed duration).

| Input Snippet (inside matched rate-limit template) | Parsed `Duration` |
| :--- | :--- |
| `"Please wait 14 minutes and 32 seconds before retrying."` | `Some(872s)` |
| `"Try again in 2 hours and 5 minutes."` | `Some(7_500s)` |
| `"Rate limit exceeded; retry after 15 minutes."` | `Some(900s)` |
| `"Wait 1 hour, 2 minutes, and 3 seconds."` | `Some(3_723s)` |
| `"Please wait 1 minute."` / `"Wait 45s"` | `Some(60s)` / `Some(45s)` |
| `"Rate limit hit 5 minutes ago."` | `None` (falls back to `cooldown_minutes_fallback`) |
| `"Wait 999999 hours"` | `Some(86_400s)` (clamped to 24 h) |
| `"Wait 0 minutes"` | `None` |

## 2. Per-Adapter Specifications

### 2.1 `coderabbit-cli` *(Milestone 1A — Local-Only)*

* **Defaults:** `capabilities = LocalWorktree`, `hourly_cap = Some(3)`, `api_key_env = "CODERABBIT_API_KEY"`, `argv = ["coderabbit", "review", "--base", "{base}"]` *(plain text is default in `coderabbit 0.9.9`; `--plain` is no longer listed in `review --help`)*. Independent circuit breaker and quota ledger from `coderabbit` Web; in M3, `compiler::vendor_config_kind()` maps both to `VendorConfigKind::CodeRabbit` so one shared `.coderabbit.yaml` is emitted without dropping either runtime adapter.
* **`trigger`:** Executes `argv` via `subprocess.rs` (`env_clear()` + allowlist + `CODERABBIT_API_KEY` if set).
  * **Exit `0` → always `CompletedSync`** (never scans stdout/stderr for `"rate limit"`, so reviewing code *about* rate limiters is never discarded).
  * **Non-zero exit:** check `rate_limit_exit_codes` or anchored rate-limit templates (from M0.4) / `rate_limit_patterns` against **`stderr`** → `RateLimited { retry_after: parse_human_duration(...), scope: RollingWindow }`.
  * Other non-zero exit or timeout → `FailedTransient { ambiguous: false, .. }`.
* **`probe`:** Always `NoSignalYet` (synchronous subprocess).

### 2.2 `command` *(Milestone 1A — Local-Only)*

* **Defaults:** `capabilities = LocalWorktree`. `argv` is required and non-empty.
* **Placeholder substitution:** Replaces **only** the 4 exact tokens `{pr}`, `{repo}`, `{head_sha}`, `{base}` within each discrete `argv` element—never splits whitespace, never invokes a shell, and leaves other `{...}` braces untouched (so JSON like `{"disableAllHooks": true}` passes verbatim). Returns `AdapterError::UnsupportedMode` if a referenced token is unavailable (e.g., `{pr}` during `run`).
* **Environment allowlist (`src/adapters/subprocess.rs`):** Calls `Command::new(&argv[0]).env_clear()`, then copies **only**: `PATH`, `HOME`, `USER`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, plus each entry listed in `env_passthrough` (and the provider's own `api_key_env` if defined). Prevents leaking `ACTIONS_ID_TOKEN_REQUEST_TOKEN`, `AWS_*`, `GITHUB_TOKEN`, `SECONDCHAIR_GITHUB_TOKEN`, `CARGO_REGISTRY_TOKEN`, `NPM_TOKEN`, etc.
* **Outcome & timeout:** Exit `0` → always `CompletedSync`. Non-zero exit matching `rate_limit_exit_codes` or `rate_limit_patterns` on `stderr` → `RateLimited`. Timeout (`provider.timeout_seconds.unwrap_or(routing.local_timeout_seconds)`) calls `child.kill().await` and `child.wait().await`, returning `FailedTransient { ambiguous: false, .. }`.

### 2.3 `coderabbit` *(Milestone 1B — PR Bot)*

* **Defaults:** `capabilities = PullRequest`, `trigger_mode = Comment`, `breaker_scope = Provider` *(recommend `ProviderAuthor` for multi-author repos after M0.1)*, `api_base_url = "https://api.coderabbit.ai"` (EU: `"https://api.eu.coderabbit.ai"`), `api_key_env = "CODERABBIT_API_KEY"`, `mention_command = "@coderabbitai review"`, `bot_login = "coderabbitai[bot]"`, `app_slug = "coderabbitai"`, `preflight_usage = true`.
* **`preflight`:** If `!preflight_usage` or `api_key_env` is unset, return `Proceed`. Otherwise `GET {api_base_url}/v1/usage` with `x-coderabbitai-api-key`. `429` → `RateLimited { scope: RollingWindow }`; `200` → inspect `callerUsage` (exact schema locked in M0.3; unrecognized or `forbidden` restricted section → `ProceedWithWarning`); `401 | 403 | 404 | 5xx` or transport error → `ProceedWithWarning`.
* **`trigger`:**
  * `comment`: `POST /repos/{owner}/{repo}/issues/{pr}/comments` with `mention_command` + marker. `5xx`/post-connect timeout → `FailedTransient { ambiguous: true, .. }`; pre-connect errors → `FailedTransient { ambiguous: false, .. }`.
  * `api`: Requires `api_key_env` (`AdapterError::MissingSecretEnv` if unset). `POST {api_base_url}/v1/repositories/{repo_id}/pull-requests/{pr}/review` with `x-coderabbitai-api-key` and optional `org_id`/`org_name`. `2xx` → `Dispatched`; `429` → `RateLimited`; `401 | 403` → `AdapterError::AuthRejected { status, reason }`; `5xx`/timeout → `FailedTransient { ambiguous: true, .. }`. *(Never appends `--use-credits`.)*
* **`probe`:** (Section 1.2 filters + recency precedence + anchored templates.)
  * Check runs (`app.slug == "coderabbitai"`, `head_sha == receipt.sha`): anchored rate-limit template in `name`/`output_title` (e.g., `"Review rate limited"`) → `RateLimited { scope: RollingWindow }`; `queued | in_progress` → `InProgress`; `completed/success` → `Succeeded`; `completed/(skipped | neutral)` with benign text or `completed/cancelled` → `FailedBenign`; `completed/(failure | timed_out | action_required)` without quota text → ignored (allows companion PR review to win, or cascades at `provider_timeout`).
  * Issue comments (`coderabbitai[bot]`): anchored rate-limit template on first non-empty line → `RateLimited { retry_after: parse_human_duration(...), scope: RollingWindow }`. *(If M0.3 finds in-place edits, enable `allow_in_place_edit`.)*
  * PR reviews (`coderabbitai[bot]`, Section 1.2) → `Succeeded`.

### 2.4 `greptile` *(Milestone 1B — PR Bot)*

* **Defaults:** `capabilities = PullRequest`, `trigger_mode = Api`, `api_base_url = "https://api.greptile.com"`, `api_key_env = "GREPTILE_API_KEY"`, `post_comments = true`, `mention_command = "@greptileai review"`, `bot_login = "greptile-apps[bot]"`, `app_slug = "greptile-apps"`.
* **`trigger`:**
  * `api`: Requires `api_key_env` (`Authorization: Bearer <key>`).
    1. If config `repository_id` is `None`, call `GET {api_base_url}/v1/repositories` with `.query(&[("remoteUrl", format!("github.com/{repo}"))])` (requires `reqwest` `query` feature) and extract `id`.
    2. `POST {api_base_url}/v1/code-reviews` with `{"repositoryId": id, "changeType": "MERGE_REQUEST", "mergeRequestKey": "<pr>", "post": post_comments}` (`post: true` overrides Greptile's silent `false` default).
    3. `2xx` → `Dispatched { remote_review_id: Some(resp.id), .. }`; `402` → `RateLimited { scope: BillingCycle, retry_after: None }`; `429` → `RateLimited { scope: RollingWindow, retry_after: parse_retry_after }`; `401 | 403` → `AdapterError::AuthRejected`; `5xx`/post-connect timeout → `FailedTransient { ambiguous: true, .. }` (saved as `Unconfirmed`; check list-by-PR recovery in M0.7); pre-connect error → `FailedTransient { ambiguous: false, .. }`.
  * `comment`: Posts `mention_command` + marker.
* **`fetch_remote_status`:** `GET {api_base_url}/v1/code-reviews/{percent_encode(remote_review_id)}` with `Authorization: Bearer <key>`. `200`/`404` stored in `snapshot.remote_polls`; transport errors, `429`, `5xx`, `401`/`403` recorded in `snapshot.failed_remote_polls`.
* **`probe`:**
  1. When `receipt.remote_review_id` is `Some(id)`:
     * `remote_polls[id].http_status == 200`:

| Greptile `status` | `skipReason` | `ProbeVerdict` |
| :--- | :--- | :--- |
| `PENDING` \| `REVIEWING_FILES` \| `GENERATING_SUMMARY` | — | `InProgress` |
| `COMPLETED` | — | `Succeeded` |
| `SKIPPED` | `CREDITS_EXHAUSTED` \| `FREE_PLAN_LIMIT_REACHED` \| `OPEN_SOURCE_LIMIT_REACHED` \| `SPEND_LIMIT_REACHED` \| `SUBSCRIPTION_INACTIVE` \| `SUBSCRIPTION_UNPAID` | `RateLimited { scope: BillingCycle }` (refunds same-window `charged_credits`) |
| `SKIPPED` | `NO_REVIEWABLE_FILES` \| `NO_REVIEW_NEEDED` \| `CANCELLED` \| `AUTHOR_NOT_COVERED` \| `BILLING_CHECK_UNAVAILABLE` \| *(unknown)* | `FailedBenign` (refunds same-window `charged_credits`) |
| `FAILED` | — | `FailedBenign` (check `failureReason` for anchored rate-limit/credit template first) |

     * `remote_polls[id].http_status == 404` → `FailedBenign { reason: "remote_review_not_found" }`.
     * Absent / in `failed_remote_polls` / other non-`200` → `NoSignalYet`.
  2. When `remote_review_id` is `None` (`comment` mode or `Unconfirmed` before recovery): inspect `greptile-apps` check runs and `greptile-apps[bot]` reviews/comments using Section 1.2 rules.

### 2.5 `cubic` *(Milestone 2 / `v0.1.1` — PR Bot)*

* **Defaults:** `capabilities = PullRequest`, comment-only (`@cubic-dev-ai review this PR`), `bot_login = "cubic-dev-ai[bot]"`, `app_slug = "cubic-dev-ai"`.
* **`probe`:** (Section 1.2 filters + recency precedence + anchored templates.)
  * Check runs (`app.slug == "cubic-dev-ai"`, `head_sha == receipt.sha`): anchored quota template in `name`/`output_title` (`BillingCycle` for monthly/plan/credit limit, `FairUse` for rate limit); `queued | in_progress` → `InProgress`; `completed/success` → `Succeeded`; `completed/(skipped | neutral | cancelled)` → `FailedBenign`; `completed/(failure | timed_out | action_required)` without quota text → ignored (allows companion review or timeout cascade).
  * PR reviews (`cubic-dev-ai[bot]`, Section 1.2: `submitted_at`, `commit_id == Some(receipt.sha)`, baseline ID) → `Succeeded`.
  * Issue comments (`cubic-dev-ai[bot]`, Section 1.2): anchored quota template on first non-empty line → `RateLimited`.

### 2.6 `sourcery` *(Milestone 2 / `v0.1.1` — PR Bot)*

* **Defaults:** `capabilities = PullRequest`, comment-only (`@sourcery-ai review`), `bot_login = "sourcery-ai[bot]"`, `status_context = "Sourcery review"`.
* **`probe`:** (Section 1.2 filters + recency precedence + anchored templates.)
  * Commit status (`context == status_context`, `creator == sourcery-ai[bot]`, `sha == receipt.sha`): `pending` → `InProgress`; `success` → `Succeeded`; `failure | error` → `RateLimited` (`BillingCycle` or `RollingWindow`) **only** on anchored quota/limit description template, else `FailedBenign`.
  * PR reviews (`sourcery-ai[bot]`, Section 1.2: `submitted_at`, `commit_id == Some(receipt.sha)`, baseline ID) → `Succeeded`.
  * Issue comments (`sourcery-ai[bot]`, Section 1.2): anchored quota/limit template on first non-empty line → `RateLimited`.

## 3. CLI Reference, Exit Codes & `--json` Envelope

### 3.1 Global Flags & Subcommands

Global flags: `--config <path>`, `--state-backend <auto|file|github_actions_var>`, `--state-file <path>`, `--json`, `--verbose` (`-v`), `--quiet` (`-q`).

| Subcommand | Flags | Milestone | Notes |
| :--- | :--- | :---: | :--- |
| `run` | `[--base <branch>] [--dry-run]` | M1A | Synchronous local cascade across `LocalWorktree` with `File::lock` reservation. Default `--base`: `git symbolic-ref --quiet --short refs/remotes/origin/HEAD` (strip `origin/`), else `main`, else `master`, else exit `2`. Without `--json`, streams winner stdout. |
| `status` | `[--repo <owner/repo>]` | M1A | `--repo` selects `GithubActionsVarStore` (not in-memory filtering). Prints `name`, `kind`, `capabilities`, priority, `enabled`, health (`READY`, `COOLDOWN until <UTC>`, `EXHAUSTED until <UTC>`, `DISABLED`), `1h`/`7d` counts, `monthly_count`/`monthly_cap`/`remaining` (`null` / `—` if uncapped), active `author_cooldowns`, and `pending_dispatches`. Also warns if local vendor configs have native auto-review enabled (v0.1 detector). |
| `reset` | `[--repo <owner/repo>] [--provider <name>] [--clear-pending] [--force]` | M1A | Clears `cooldown_until`/`cooldown_kind`/`exhausted_until`/`author_cooldowns`/`consecutive_timeouts` (preserves `monthly_count` & `dispatch_timestamps`). `--clear-pending` **with** `--provider P` clears only `P`'s pending receipts and removes `P` from their uncompleted ledger entries; **without** `--provider` clears **all** pending receipts, clears `exhausted_waiting`, and removes uncompleted ledger entries for those PRs. Always sets `last_reset_at = Some(now)`. Checks remote `revision` when `!is_ci` unless `--force`. |
| `dispatch` | `--repo <owner/repo> --pr <number> [--event-action <opened\|synchronize\|reopened\|ready_for_review>] [--dry-run] [--fail-on-exhausted] [--force]` | M1B | Routes across `PullRequest`. Manual invocation (no `--event-action`) may retry `attempted_providers` whose breaker has cleared. `--dry-run` performs zero writes/triggers/comments. Local `!is_ci` checks remote `revision` unless `--force`. |
| `reconcile` | `--repo <owner/repo> (--pr <number> \| --sha <sha> \| --all-pending) [--dry-run] [--force]` | M1B | Checks live `GET /pulls/{n}` before mutating. `--sha` matches active pending receipts and falls back to `/commits/{sha}/pulls`. `--dry-run` performs zero writes/triggers/comments. |
| `init` | `[--force] [--no-workflow]` | M1B | Writes `.secondchair.toml` and `.github/workflows/secondchair.yml` (rendering the workflow's bot `login`/`app.slug` allowlists directly from config; refuses overwrite without `--force`, exit `3`). Runs read-only native auto-review detection and prints only non-automatable setup steps (`SECONDCHAIR_GITHUB_TOKEN`, native auto-review toggles, Sourcery dashboard if enabled, `pull_request_target` event policy note for public fork PRs). |
| `sync` | `[--check] [--dry-run] [--force] [--backup]` | M3 | Compiles one shared config file per enabled `VendorConfigKind` (neither `coderabbit` nor `coderabbit-cli` runtime adapter is dropped) and updates `.secondchair/sync.lock`. |

### 3.2 Exit Codes

| Code | Meaning |
| :---: | :--- |
| `0` | Success (including no-op, skipped PR, `AlreadyCompleted`, `Unconfirmed`, `sync --check` clean, and CI `dispatch` `AllExhausted` by default) |
| `1` | General runtime / transport / `StateError::Conflict` / `StateError::BudgetExceeded` / GitHub 5xx after retries |
| `2` | CLI usage error (`clap`), config parse/validation error, unresolvable `--base`, `--state-backend file` with `--repo` and no explicit path |
| `3` | Overwrite refusal (`sync`/`init` existing unmanaged or hand-edited file without `--force`) |
| `4` | `sync --check` drift detected (missing or out-of-date generated file / lockfile) |
| `5` | Authentication / permission error (`401`/`403` on GitHub API, missing `SECONDCHAIR_GITHUB_TOKEN`, or all eligible providers skipped due to `MissingSecretEnv`/`AuthRejected`) |
| `6` | All providers exhausted or in cooldown (`secondchair run`, or `dispatch --fail-on-exhausted`) |
| `7` | All eligible providers failed transiently / timed out (`secondchair run`) |

### 3.3 Uniform `--json` Output Envelope

All `tracing` logs write strictly to `stderr`. When `--json` is passed, `stdout` is a single JSON object whose `data` serializes `DispatchReport` / `ReconcileAction` (or `StatusReport` / `LocalRunReport` / `ResetReport` / `SyncReport`) directly:

```json
{
  "schema_version": 1,
  "command": "dispatch",
  "ok": true,
  "timestamp": "2026-12-17T16:24:47Z",
  "data": { "action": "dispatched", "receipt": { "...": "..." }, "superseded": null, "skipped": [] },
  "warnings": [],
  "error": null
}
```

## 4. Annotated `.github/workflows/secondchair.yml`

`secondchair init` renders the bot `login`, `app.slug`, and `status.context` allowlists directly from the enabled PR providers in `.secondchair.toml` (example below shows `coderabbit` + `greptile` for M1B; add `cubic`/`sourcery` or re-run `init` when enabling M2 adapters).

```yaml
name: secondchair

on:
  # Default: `pull_request` works on private and public repos (GitHub blocked
  # `pull_request_target` by default on public repos effective Dec 2, 2026).
  # To route EXTERNAL FORK PRs on a public repo:
  #   1. Replace `pull_request:` with `pull_request_target:`.
  #   2. Add a GitHub Actions event policy allowing `pull_request_target` for this file.
  #   3. Set `triggers.dispatch.forks = true` in `.secondchair.toml`.
  #   4. Remove the same-repo guard on `pull_request` below (NEVER check out PR head!).
  pull_request:
    types: [opened, synchronize, reopened, ready_for_review]
  issue_comment:
    types: [created] # add `edited` only if M0.3 shows in-place rate-limit comment edits
  pull_request_review:
    types: [submitted]
  check_run:
    types: [completed]
  status:
  schedule:
    # Watchdog safety net (note: GitHub auto-disables scheduled workflows after 60 days
    # of inactivity on public repos and may delay runs under peak load).
    - cron: "*/15 * * * *"
  workflow_dispatch:
    inputs:
      mode:
        type: choice
        options: [reconcile-all, dispatch, status]
        default: reconcile-all
      pr:
        type: string
        required: false

permissions:
  contents: read # default GITHUB_TOKEN stays strictly read-only

jobs:
  route:
    runs-on: ubuntu-latest
    # Evaluated BEFORE entering the concurrency queue and BEFORE billing a runner minute.
    # Note: `vars.SECONDCHAIR_STATE` is read here strictly as a billing skip-gate for idle
    # `schedule` ticks (saving ~2,900 min/mo on private repos). The binary itself ALWAYS
    # reads/writes fresh state via the GitHub REST API.
    if: >-
      (github.event_name == 'pull_request' &&
        github.event.pull_request.head.repo.full_name == github.repository &&
        github.actor != 'dependabot[bot]') ||
      github.event_name == 'pull_request_target' ||
      (github.event_name == 'issue_comment' &&
        github.event.issue.pull_request != null &&
        github.event.comment.user.type == 'Bot' &&
        contains(fromJSON('["coderabbitai[bot]","greptile-apps[bot]"]'),
                 github.event.comment.user.login)) ||
      (github.event_name == 'pull_request_review' &&
        github.event.pull_request.head.repo.full_name == github.repository &&
        github.event.review.user.type == 'Bot' &&
        contains(fromJSON('["coderabbitai[bot]","greptile-apps[bot]"]'),
                 github.event.review.user.login)) ||
      (github.event_name == 'check_run' &&
        contains(fromJSON('["coderabbitai","greptile-apps"]'),
                 github.event.check_run.app.slug)) ||
      (github.event_name == 'schedule' &&
        vars.SECONDCHAIR_STATE != '' &&
        (!contains(vars.SECONDCHAIR_STATE, '"pending_dispatches":{}') ||
         contains(vars.SECONDCHAIR_STATE, '"exhausted_waiting":true'))) ||
      github.event_name == 'workflow_dispatch'

    # Job-level FIFO queue (up to 100 runs, May 2026). `cancel-in-progress` MUST be false.
    concurrency:
      group: secondchair-state-${{ github.repository }}
      cancel-in-progress: false
      queue: max

    steps:
      # Node 24-compatible major (Node 20 was removed from hosted runners in 2026);
      # pin to a full commit SHA in production. Never checks out PR head.
      - uses: actions/checkout@v6
        with:
          ref: ${{ github.event.repository.default_branch }}
          sparse-checkout: .secondchair.toml
          sparse-checkout-cone-mode: false
          persist-credentials: false

      - uses: <owner>/secondchair@v0.1.0 # pin to full commit SHA in production
        with:
          github-token: ${{ secrets.SECONDCHAIR_GITHUB_TOKEN }}
          event-name: ${{ github.event_name }}
          event-action: ${{ github.event.action }}
          pr-number: ${{ github.event.pull_request.number || github.event.issue.number || github.event.check_run.pull_requests[0].number || inputs.pr }}
          commit-sha: ${{ github.event.check_run.head_sha || github.event.sha }}
          dispatch-mode: ${{ inputs.mode }}
        env:
          CODERABBIT_API_KEY: ${{ secrets.CODERABBIT_API_KEY }}
          GREPTILE_API_KEY: ${{ secrets.GREPTILE_API_KEY }}
```

*(When `sourcery` is enabled in M2, `init` appends `(github.event_name == 'status' && github.event.context == 'Sourcery review' && github.event.state != 'pending')` and `sourcery-ai[bot]`. Fork PRs do not receive secrets on `pull_request_review`, so they reconcile via `issue_comment`, `check_run`, `status`, and `schedule`.)*

### 4.1 Token Permissions (`SECONDCHAIR_GITHUB_TOKEN`)

Built-in `GITHUB_TOKEN` returns `403 Forbidden` on `/actions/variables`. Supply a fine-grained PAT (or GitHub App token once M0.1 confirms `@mention` acceptance) with:

| Permission | Level | Why |
| :--- | :--- | :--- |
| **Variables** (Actions) | Read and write | Read/write `SECONDCHAIR_STATE` via REST *(note: can write any repo variable — see [03 §6](03-state-concurrency-and-security.md#6-threat-model--mitigations))* |
| **Pull requests** | Read-only | `GET /pulls/{n}`, `GET /pulls/{n}/reviews`, `GET /commits/{sha}/pulls` |
| **Issues** | Read and write | `GET/POST /issues/{n}/comments` (`@mention` triggers & marker recovery) |
| **Checks** | Read-only | `GET /commits/{sha}/check-runs` |
| **Commit statuses** | Read-only | `GET /commits/{sha}/statuses` |
| **Metadata** | Read-only | Implicit |

*(Note: a separate `mention-token` split is deferred unless M0.1 proves a vendor ignores `user.type == "Bot"` mentions; see Fork #7.)*

## 5. `action.yml` Interface, Distribution & Supply-Chain Integrity

`action.yml` is a **composite action** (`shell: bash`) with **zero `${{ ... }}` interpolation inside `run:`** (every input passed strictly via `env:`). Supported targets are **Linux and macOS** (no prebuilt Windows binary).

### 5.1 Inputs, Outputs & Event Routing

| Input | Required | Default | Purpose |
| :--- | :---: | :--- | :--- |
| `github-token` | Yes | — | Exported as `SECONDCHAIR_GITHUB_TOKEN` |
| `event-name` | No | `${{ github.event_name }}` | Selects subcommand |
| `event-action` | No | `${{ github.event.action }}` | Passed to `dispatch --event-action` |
| `pr-number` | No | `""` | Numeric PR ID for `dispatch` / `reconcile --pr` |
| `commit-sha` | No | `""` | Passed to `reconcile --sha` when `pr-number` is empty (`check_run` on fork PRs, `status`) |
| `dispatch-mode` | No | `reconcile-all` | Used when `event-name == workflow_dispatch` (`reconcile-all \| dispatch \| status`) |
| `config` | No | `""` | Optional `--config` path override |
| `build-from-source` | No | `"false"` | Force `cargo build --release --locked` from `$GITHUB_ACTION_PATH` |

**Outputs:** `action` (exact `snake_case` discriminant of `DispatchReport` / `ReconcileAction`), `provider`, and `json` (compact JSON envelope written via random heredoc delimiter to `$GITHUB_OUTPUT`).

**Event routing:**
* `pull_request` / `pull_request_target` → `dispatch --repo "$GITHUB_REPOSITORY" --pr "$PR_NUMBER" --event-action "$EVENT_ACTION"`
* `issue_comment` / `pull_request_review` / `check_run` / `status` → `reconcile --repo "$GITHUB_REPOSITORY" --pr "$PR_NUMBER"` (or `--sha "$COMMIT_SHA"` if `PR_NUMBER` is empty)
* `schedule` → `reconcile --repo "$GITHUB_REPOSITORY" --all-pending`
* `workflow_dispatch` → `reconcile --all-pending`, `dispatch --pr "$PR_NUMBER"`, or `status --repo "$GITHUB_REPOSITORY"` per `dispatch-mode`

### 5.2 Binary Distribution & Verification

* **Prebuilt targets:** `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `x86_64-apple-darwin`, `aarch64-apple-darwin`.
* **Integrity:** Release workflow publishes to a **GitHub immutable release** with `actions/attest-build-provenance` (verified via `gh attestation verify` when `gh` is available on the runner), **plus** `checksums/SHA256SUMS` committed in `$GITHUB_ACTION_PATH` as offline defense in depth. Downloads go to `"$RUNNER_TEMP"` (optionally cached with a Node 24-compatible `actions/cache` major, pinned by SHA) and are verified with `sha256sum -c` / `shasum -a 256 -c` before extracting or setting `+x`.
* **Source fallback** (`build-from-source: "true"` or unsupported arch): `cargo build --release --locked --manifest-path "$GITHUB_ACTION_PATH/Cargo.toml" --target-dir "$RUNNER_TEMP/secondchair-target"` (fails clearly if `rustc < 1.89`; never reads `"$GITHUB_WORKSPACE"`).
