# 01 — Architecture & Public Contracts

## 1. Crate & Module Layout

Single package (`secondchair`), binary + unstable library crate (`src/lib.rs` + `src/main.rs`), **Rust Edition 2024**. `src/lib.rs` is marked `#[doc(hidden)]` / **unstable until `1.0`** (so types like `reqwest::Client` in `AdapterRuntime` do not leak into a semver promise while still allowing integration tests and `FakeAdapter` injection).

```text
secondchair/
├── Cargo.toml                  # rust-version = "1.89", edition = "2024"
├── clippy.toml                 # disallowed-types: HashMap/HashSet in state & compiler
├── action.yml                  # Reusable composite GitHub Action (release binary + checksum + source fallback)
├── checksums/SHA256SUMS        # Pinned SHA-256 digests (alongside immutable release + provenance attestation)
├── docs/design/                # This design suite (00..06)
├── src/
│   ├── lib.rs                  # Internal/unstable public exports for bin & integration tests
│   ├── main.rs                 # Thin entrypoint: tracing stderr init, clap parse, exit-code mapping
│   ├── types.rs                # Validated newtypes (RepoSlug, CommitSha, PrNumber, ProviderName, ResetDay) & enums
│   ├── error.rs                # Domain error taxonomy (thiserror) + ExitCode mapping
│   ├── clock.rs                # Clock trait, SystemClock
│   ├── env.rs                  # EnvLookup trait, OsEnv (avoids global env mutation in tests)
│   ├── config/
│   │   ├── mod.rs              # Config structs (tagged #[serde(tag = "kind")] ProviderConfig), TOML load()
│   │   ├── validate.rs         # Cross-field validation
│   │   └── detect.rs           # Read-only detector for active native auto-review in existing vendor configs (v0.1)
│   ├── state/
│   │   ├── mod.rs              # StateStore trait, State structs, ProviderHealth evaluation
│   │   ├── quota.rs            # Rolling 1h/7d windows & UTC reset_day billing-cycle math
│   │   ├── compact.rs          # Deterministic 4-step compaction
│   │   ├── file.rs             # FileStateStore (XDG default, mandatory File::lock reservation, atomic rename, 0600)
│   │   └── github_var.rs       # GithubActionsVarStore (REST GET/POST/PATCH, never ${{ vars.* }})
│   ├── github/
│   │   ├── mod.rs              # GitHubClient trait, normalized DTOs, marker format/parse
│   │   ├── client.rs           # ReqwestGitHubClient (pagination, rel="last" tail walk, 429/5xx backoff)
│   │   └── retry.rs            # Retry-After & X-RateLimit-Reset header parsing
│   ├── engine/
│   │   ├── mod.rs              # Engine struct, constructor, report enums, shared routing helpers
│   │   ├── local.rs            # Local synchronous run_local() with lock→reserve→unlock→run→settle (M1A)
│   │   ├── ops.rs              # status() & reset() (M1A)
│   │   ├── dispatch.rs         # PR dispatch flow (live head_sha, skip rules, marker idempotency, cascade) (M1B)
│   │   └── reconcile.rs        # Single-PR & --all-pending reconcile, live PR check, timeout & late-success (M1B)
│   ├── adapters/
│   │   ├── mod.rs              # ReviewAdapter trait, registry builder, AdapterRuntime
│   │   ├── duration.rs         # Dedicated human-duration parser (not chrono, 24h clamp)
│   │   ├── subprocess.rs       # Explicit argv, shell denylist, env_clear() allowlist, timeout (M1A)
│   │   ├── coderabbit_cli.rs   # M1A (local CLI, independent bucket)
│   │   ├── command.rs          # M1A (restricted local-only fallback)
│   │   ├── probe_helpers.rs    # floor_whole_second, author/app.slug checks, anchored templates (M1B)
│   │   ├── coderabbit.rs       # M1B (Web/GitHub App)
│   │   ├── greptile.rs         # M1B (REST v1 + comment fallback)
│   │   ├── cubic.rs            # M2 (v0.1.1)
│   │   └── sourcery.rs         # M2 (v0.1.1)
│   ├── compiler/               # M3 (v0.2.0, compiled unconditionally — no Cargo feature flag)
│   │   ├── mod.rs              # VendorConfigKind, vendor_config_kind(), plan_sync(), apply_sync()
│   │   ├── lockfile.rs         # .secondchair/sync.lock SHA-256 manifest read/write/verify
│   │   ├── merge.rs            # Canonical [overrides.<vendor>] recursive deep-merge & rule ID slugifier
│   │   └── emitters.rs         # Per-VendorConfigKind deterministic renderers
│   └── cli/
│       ├── mod.rs              # clap definitions, subcommand dispatch
│       ├── output.rs           # Uniform --json envelope & human table formatters
│       └── init.rs             # Starter .secondchair.toml & .github/workflows/secondchair.yml templates
└── tests/
    ├── fixtures/               # Sanitized vendor JSON payloads (captured in Milestone 0)
    ├── golden/                 # Expected compiled vendor configs (Milestone 3)
    └── *.rs                    # Integration, wiremock, and stub-CLI tests
```

## 2. Toolchain & Dependency Plan

* **MSRV:** `rust-version = "1.89"` (required for stable `std::fs::File::lock` / `try_lock` in M1A and `serde-saphyr` `3.1` in M3).
* **Edition:** `edition = "2024"`.
* **Static `musl` constraint:** Zero OpenSSL or `libyaml` C-FFI dependencies. Supported prebuilt targets: Linux (`x86_64`, `aarch64` `musl`) and macOS (`x86_64`, `aarch64`).
* Exact patch versions live in `Cargo.lock` (checked by the MSRV CI job); table lists major.minor floors only.

| Crate | Floor | MSRV | Features / Constraints | Introduced | Purpose |
| :--- | :--- | :--- | :--- | :---: | :--- |
| `serde` | `1` | `1.31` | `["derive"]` | M1A | Serialization of config, state, DTOs, JSON output |
| `serde_json` | `1` | `1.56` | default (`BTreeMap` backing; do **not** enable `preserve_order`) | M1A | State JSON, REST APIs, `--json` envelope, merge |
| `toml` | `1.2` | `1.85` | `["parse", "display", "serde"]` | M1A | `.secondchair.toml` parsing (TOML-only input in v1) |
| `tokio` | `1.54` | `1.85` | `["rt-multi-thread", "macros", "process", "time", "io-util", "fs", "sync"]` | M1A | Async runtime, subprocesses, timeouts |
| `clap` | `4.6` | `1.85` | `["derive", "env", "wrap_help"]` | M1A | CLI parsing (exit code `2` on usage error) |
| `chrono` | `0.4` | `1.62` | `default-features = false, features = ["clock", "serde", "std"]` | M1A | UTC timestamps, RFC 3339 parsing/formatting |
| `thiserror` | `2` | `1.68` | default | M1A | Typed library error enums |
| `async-trait` | `0.1` | `1.56` | default | M1A | Dyn-compatible `ReviewAdapter`, `StateStore`, `GitHubClient` |
| `tracing` | `0.1` | `1.65` | default | M1A | Structured diagnostic logs |
| `tracing-subscriber` | `0.3` | `1.65` | `["env-filter", "fmt"]` | M1A | Always writes to `stderr` so `stdout` stays clean |
| `tempfile` | `3` | `1.63` | default | M1A | Atomic temp-file creation in `FileStateStore` |
| `reqwest` | `0.13` | `1.85` | `default-features = false, features = ["rustls", "json", "query", "http2", "charset", "system-proxy"]` | M1B | HTTPS client (`rustls` + non-FIPS `aws-lc-rs`, `query` is opt-in in `0.13`) |
| `serde-saphyr` | `3.1` | `1.89` | `default-features = false, features = ["serialize"]` *(emit-only; excludes `deserialize` and `include`)* | M3 | Pure-Rust YAML emission (`#![forbid(unsafe_code)]`) |
| `similar` | `3.2` | `1.85` | `["inline", "text"]` | M3 | Unified diffs for `sync --dry-run` |
| `sha2` | `0.10` | `1.60` | default | M3 | SHA-256 digests for `.secondchair/sync.lock` |
| `wiremock` *(dev)* | `0.6` | — | default | M1B | Local HTTP mocking of GitHub & vendor APIs |

> **Note on `reqwest` `0.13` + `musl`:** Non-FIPS `aws-lc-rs` compiles via `cc` using pre-generated bindings (`cmake` and Go are required only for `fips`), needing only a `musl` C compiler (`musl-tools` / `cross`). Minimal `scratch`/`alpine` containers running the binary must install `ca-certificates` for `rustls-platform-verifier` (GitHub-hosted Ubuntu runners include them).

## 3. Core Public Types & Trait Signatures

### 3.1 Validated Newtypes & Enums (`src/types.rs`)

```rust
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Duration;

/// Validated `owner/name` slug (`[A-Za-z0-9._-]+`, rejecting `.`, `..`, `/`, whitespace).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoSlug {
    owner: String,
    name: String,
}

/// Validated 40- or 64-character lowercase hexadecimal Git commit SHA.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CommitSha(String);

/// Non-zero GitHub pull request number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PrNumber(pub NonZeroU64);

/// Validated provider instance name (`^[a-z0-9][a-z0-9_-]{0,62}$`, excluding `"none"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProviderName(String);

/// Validated billing-cycle reset day of month (`1..=28`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct ResetDay(u8);

/// Strictly separated in v1: PR bots run in `PullRequest`; subprocess tools run in `LocalWorktree`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capabilities {
    PullRequest,
    LocalWorktree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[serde(rename = "coderabbit")]
    CodeRabbit,
    #[serde(rename = "coderabbit-cli")]
    CodeRabbitCli,
    Greptile,
    Cubic,
    Sourcery,
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerMode {
    Comment,
    Api,
    Subprocess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitScope {
    RollingWindow,
    FairUse,
    BillingCycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum BreakerScope {
    #[default]
    #[serde(rename = "provider")]
    Provider,
    #[serde(rename = "provider+author")]
    ProviderAuthor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CooldownKind {
    RateLimit,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    #[default]
    Pending,
    /// `POST` returned an ambiguous error/timeout; `reconcile` adopts or evicts without tripping the breaker.
    Unconfirmed,
}
```

### 3.2 Dispatch, Receipt & Snapshot DTOs

```rust
#[derive(Debug, Clone)]
pub struct DispatchContext {
    pub mode: DispatchMode,
    /// 1-based dispatch index for `(pr_number, sha)` (incremented on cascade/re-dispatch; resets to 1 on new SHA).
    pub attempt: u32,
    pub now: DateTime<Utc>,
    pub dry_run: bool,
    /// Formatted `<!-- secondchair:v1 provider=<name> sha=<sha> attempt=<n> -->` for PR triggers.
    pub marker: Option<String>,
}

#[derive(Debug, Clone)]
pub enum DispatchMode {
    PullRequest {
        repo: RepoSlug,
        repo_id: u64,
        pr_number: PrNumber,
        head_sha: CommitSha,
        base_ref: String,
        is_fork: bool,
        is_draft: bool,
        author_login: String,
    },
    LocalWorktree {
        worktree_root: PathBuf,
        base_ref: String,
        head_sha: Option<CommitSha>,
        repo: Option<RepoSlug>,
        timeout: Duration,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReceipt {
    pub pr_number: PrNumber,
    pub sha: CommitSha,
    pub provider: ProviderName,
    pub attempt: u32,
    #[serde(default)]
    pub status: ReceiptStatus,
    /// Lowercased PR author login (used when `breaker_scope = "provider+author"`).
    pub pr_author: String,
    /// For comment triggers: GitHub's `comment.created_at`. For API/Unconfirmed: pre-POST `clock.now()`.
    pub dispatched_at: DateTime<Utc>,
    pub first_in_progress_at: Option<DateTime<Utc>>,
    pub trigger_comment_id: Option<u64>,
    /// Populated only when `dispatch` performs a same-SHA re-dispatch (`attempt > 1` or recent `last_reset_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_check_run_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_status_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_review_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_review_id: Option<String>,
    pub trigger_mode: TriggerMode,
    /// UTC billing-window start and credits debited at dispatch time (`None`/`0` when `monthly_cap` is unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charged_window_start: Option<DateTime<Utc>>,
    #[serde(default)]
    pub charged_credits: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrActivitySnapshot {
    pub repo: RepoSlug,
    pub pr_number: PrNumber,
    pub head_sha: CommitSha,
    pub captured_at: DateTime<Utc>,
    pub issue_comments: Vec<GhIssueComment>,
    pub reviews: Vec<GhPullReview>,
    pub check_runs: Vec<GhCheckRun>,
    pub commit_statuses: Vec<GhCommitStatus>,
    /// Keyed by `PendingReceipt.remote_review_id`, pre-fetched by `Engine::reconcile` (`200` / `404`).
    pub remote_polls: BTreeMap<String, RemotePollPayload>,
    /// Remote review IDs whose poll failed transiently (transport error, `429`, `5xx`, or `401`/`403`).
    #[serde(default)]
    pub failed_remote_polls: BTreeMap<String, String>,
    /// True if any GitHub list endpoint hit `routing.max_github_pages` with unvisited pages remaining.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePollPayload {
    pub provider_kind: ProviderKind,
    pub fetched_at: DateTime<Utc>,
    pub http_status: u16,
    pub body: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhActor {
    pub id: u64,
    pub login: String,
    pub user_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhApp {
    pub id: u64,
    pub slug: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhIssueComment {
    pub id: u64,
    pub body: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub user: Option<GhActor>,
    pub performed_via_github_app: Option<GhApp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhPullReview {
    pub id: u64,
    pub body: String,
    pub state: String,
    pub commit_id: Option<CommitSha>,
    pub submitted_at: Option<DateTime<Utc>>,
    pub user: Option<GhActor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhCheckRun {
    pub id: u64,
    pub name: String,
    pub head_sha: CommitSha,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub output_title: Option<String>,
    pub output_summary: Option<String>,
    pub app: Option<GhApp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhCommitStatus {
    pub id: u64,
    pub sha: CommitSha,
    pub context: String,
    pub state: String,
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub creator: Option<GhActor>,
}
```

### 3.3 Adapter, StateStore, Report Enums & Engine Traits

```rust
use async_trait::async_trait;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightDecision {
    Proceed,
    ProceedWithWarning { reason: String },
    RateLimited { retry_after: Option<Duration>, scope: LimitScope, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerOutcome {
    Dispatched {
        trigger_comment_id: Option<u64>,
        dispatched_at_override: Option<DateTime<Utc>>,
        remote_review_id: Option<String>,
    },
    CompletedSync {
        exit_code: i32,
        stdout: String,
        stderr: String,
        duration_ms: u64,
    },
    RateLimited {
        retry_after: Option<Duration>,
        scope: LimitScope,
        reason: String,
    },
    FailedBenign {
        reason: String,
    },
    FailedTransient {
        reason: String,
        /// True when the remote host may have already accepted the request (`POST` `5xx`/post-connect timeout).
        ambiguous: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeVerdict {
    Succeeded { evidence: String },
    InProgress { evidence: String },
    RateLimited { retry_after: Option<Duration>, scope: LimitScope, reason: String },
    FailedBenign { reason: String },
    NoSignalYet,
}

#[async_trait]
pub trait ReviewAdapter: Send + Sync {
    fn name(&self) -> &ProviderName;
    fn kind(&self) -> ProviderKind;
    fn capabilities(&self) -> Capabilities;
    fn trigger_mode(&self) -> TriggerMode;

    /// Optional pre-dispatch quota check. Errors degrade to `ProceedWithWarning`.
    async fn preflight(
        &self,
        ctx: &DispatchContext,
        rt: &AdapterRuntime,
    ) -> Result<PreflightDecision, AdapterError> {
        let _ = (ctx, rt);
        Ok(PreflightDecision::Proceed)
    }

    /// Execute a single dispatch attempt. Must NOT read/write state or cascade to other providers.
    async fn trigger(
        &self,
        ctx: &DispatchContext,
        rt: &AdapterRuntime,
    ) -> Result<TriggerOutcome, AdapterError>;

    /// Optional pre-fetch hook invoked by `Engine::reconcile` BEFORE building `PrActivitySnapshot`.
    async fn fetch_remote_status(
        &self,
        remote_review_id: &str,
        rt: &AdapterRuntime,
    ) -> Result<Option<RemotePollPayload>, AdapterError> {
        let _ = (remote_review_id, rt);
        Ok(None)
    }

    /// Pure, synchronous, zero-I/O verdict against the immutable pre-fetched snapshot.
    fn probe(&self, receipt: &PendingReceipt, snapshot: &PrActivitySnapshot) -> ProbeVerdict;
}

pub struct AdapterRuntime {
    pub github: Option<Arc<dyn GitHubClient>>,
    pub http: reqwest::Client,
    pub env: Arc<dyn EnvLookup>,
    pub is_ci: bool,
}

/// Exclusive advisory lock guard returned by `StateStore::lock()` (no-op for `GithubActionsVarStore`,
/// which relies on CI job-level `concurrency: queue: max`; real `std::fs::File::lock` on `FileStateStore`).
pub struct StateLockGuard(Box<dyn Send + Sync>);

#[async_trait]
pub trait StateStore: Send + Sync {
    /// Acquire exclusive lock around a short read-modify-write critical section (never held across subprocesses).
    async fn lock(&self) -> Result<StateLockGuard, StateError>;
    /// Returns `State::empty()` (revision 0) when the backing file or Actions variable does not exist yet.
    async fn load(&self) -> Result<State, StateError>;
    /// Writes compacted state atomically (or via single REST POST/PATCH for Actions variables).
    async fn save(&self, state: &State, expected_revision: Option<u64>) -> Result<(), StateError>;
    fn describe(&self) -> String;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedProvider {
    pub provider: ProviderName,
    pub category: String, // "disabled" | "cooldown" | "exhausted" | "attempted" | "auth" | "transient" | "benign"
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DispatchReport {
    Skipped { pr_number: PrNumber, reason: String },
    AlreadyPending { receipt: PendingReceipt },
    AlreadyCompleted { pr_number: PrNumber, sha: CommitSha, provider: ProviderName },
    Dispatched { receipt: PendingReceipt, superseded: Option<PendingReceipt>, skipped: Vec<SkippedProvider> },
    Unconfirmed { receipt: PendingReceipt, reason: String, skipped: Vec<SkippedProvider> },
    AllExhausted { pr_number: PrNumber, sha: CommitSha, notified: bool, skipped: Vec<SkippedProvider> },
    DryRunSelected { provider: ProviderName, attempt: u32, would_supersede: bool, skipped: Vec<SkippedProvider> },
    DryRunAllExhausted { skipped: Vec<SkippedProvider> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ReconcileAction {
    NoPending,
    EvictedClosed { pr_number: PrNumber, sha: CommitSha, provider: ProviderName },
    EvictedSuperseded { pr_number: PrNumber, old_sha: CommitSha, new_sha: CommitSha, provider: ProviderName },
    EvictedSkipped { pr_number: PrNumber, sha: CommitSha, provider: ProviderName, reason: String },
    EvictedRemovedProvider { pr_number: PrNumber, sha: CommitSha, provider: ProviderName },
    UnconfirmedAdopted { receipt: PendingReceipt },
    UnconfirmedEvicted { pr_number: PrNumber, sha: CommitSha, provider: ProviderName },
    Succeeded { pr_number: PrNumber, sha: CommitSha, provider: ProviderName, evidence: String },
    InProgress { pr_number: PrNumber, sha: CommitSha, provider: ProviderName, evidence: String },
    DeferredPollIncomplete { pr_number: PrNumber, sha: CommitSha, provider: ProviderName, reason: String },
    FailedBenign { pr_number: PrNumber, sha: CommitSha, provider: ProviderName, reason: String },
    RateLimitedCascaded { from: ProviderName, to: ProviderName, receipt: PendingReceipt },
    RateLimitedExhausted { from: ProviderName, notified: bool },
    TimedOutCascaded { from: ProviderName, to: ProviderName, receipt: PendingReceipt, breaker_tripped: bool },
    TimedOutExhausted { from: ProviderName, breaker_tripped: bool, notified: bool },
    TimedOutPollIncompleteEvicted { pr_number: PrNumber, sha: CommitSha, provider: ProviderName },
}

pub struct Engine {
    config: Config,
    adapters: Vec<Arc<dyn ReviewAdapter>>,
    store: Arc<dyn StateStore>,
    runtime: AdapterRuntime,
    clock: Arc<dyn Clock>,
}
```

## 4. Interaction Diagrams

### 4.1 `dispatch --repo <owner/repo> --pr <n>`

```mermaid
sequenceDiagram
    participant CLI
    participant Engine
    participant Store as StateStore
    participant GH as GitHubClient
    participant Adapter as ReviewAdapter

    CLI->>Engine: dispatch(repo, pr, event_action, dry_run)
    Engine->>GH: get_pull_request(repo, pr) [live head_sha, never event SHA]
    GH-->>Engine: PrMetadata (state, draft, fork, author, labels, head_sha, repo_id)
    Engine->>Store: load()
    Store-->>Engine: State (rev N)
    Engine->>Engine: Check skip rules (closed, draft, fork, author, label, base_branch, event_action)
    alt PendingReceipt exists for pr
        alt pending.sha == head_sha
            Engine-->>CLI: DispatchReport::AlreadyPending (exit 0)
        else pending.sha != head_sha
            Engine->>Engine: Evict pending as Superseded (NO breaker trip)
        end
    end
    Engine->>Engine: Check attempt_ledger[(pr, head_sha)]
    alt completed_provider.is_some()
        Engine-->>CLI: DispatchReport::AlreadyCompleted (exit 0)
    else No ledger entry & comment_marker_idempotency
        Engine->>GH: list_recent_issue_comments(repo, pr, since=last_reset_at)
        Engine->>Engine: Scan trusted-author markers (strict > last_reset_at); pick highest ID
        opt Matching trusted marker found
            alt provider == "none"
                Engine->>Engine: Set exhausted_notified = true (save if !dry_run)
            else provider == P
                Engine->>Engine: Adopt PendingReceipt for P (save if !dry_run)
                Engine-->>CLI: DispatchReport::AlreadyPending (exit 0)
            end
        end
        Note over Engine: If tail fetch succeeded with no marker (even on >500-comment PR), proceed.
    end
    Engine->>Engine: Order PullRequest candidates (promote healthy sticky from ledger)
    Note over Engine: Manual dispatch (no --event-action) may retry attempted providers now Ready.
    opt Re-dispatch (attempt > 1 or last_reset_at within 60s)
        Engine->>GH: Capture baseline_check_run_id / status_id / review_id on head_sha
    end
    loop Next healthy, eligible PullRequest candidate
        Engine->>Adapter: preflight(ctx, rt)
        alt RateLimited
            Engine->>Engine: Record cooldown/exhausted in memory, continue
        else Proceed / ProceedWithWarning
            opt dry_run
                Engine-->>CLI: DispatchReport::DryRunSelected (0 triggers, 0 saves)
            end
            Engine->>Engine: Capture t0 = clock.now() BEFORE trigger()
            Engine->>Adapter: trigger(ctx, rt)
            alt Dispatched
                Engine->>Engine: Record PendingReceipt (Pending, charged_window_start, baselines), ledger, debit
                Engine->>Store: compact & save(state, expected_rev if !is_ci)
                Engine-->>CLI: DispatchReport::Dispatched (exit 0)
            else FailedTransient (ambiguous = true)
                opt comment trigger
                    Engine->>GH: Single tail marker scan (since = t0 - 60s)
                end
                alt Marker recovered
                    Engine->>Store: Save adopted PendingReceipt (Pending)
                    Engine-->>CLI: DispatchReport::Dispatched (exit 0)
                else Not recovered (or API trigger)
                    Engine->>Store: Save PendingReceipt (status = Unconfirmed, dispatched_at = t0)
                    Engine-->>CLI: DispatchReport::Unconfirmed (NO cascade, exit 0 + warn)
                end
            else RateLimited
                Engine->>Engine: Trip breaker (provider or provider+author), record attempted, continue
            else Err(AdapterError) / FailedBenign / FailedTransient (ambiguous = false)
                Engine->>Engine: Record SkippedProvider (NO breaker trip), continue
            end
        end
    end
    alt dry_run
        Engine-->>CLI: DispatchReport::DryRunAllExhausted (0 comments, 0 saves, exit 0)
    else !dry_run
        Engine->>Engine: Mark exhausted_waiting = true; optional comment if configured & !exhausted_notified
        opt state mutated
            Engine->>Store: compact & save(state, expected_rev if !is_ci)
        end
        Engine-->>CLI: AllExhausted (exit 0; 6 if --fail-on-exhausted; 5 if all skipped for auth)
    end
```

### 4.2 `reconcile` & PendingReceipt State Machine

```mermaid
stateDiagram-v2
    [*] --> Pending: dispatch() -> Dispatched
    [*] --> Unconfirmed: trigger() -> FailedTransient (ambiguous)
    Unconfirmed --> Pending: marker adopted
    Unconfirmed --> Succeeded: vendor Succeeded signal
    Unconfirmed --> Evicted: no signal past provider_timeout\n(no breaker trip; retryable)
    Pending --> Evicted: PR closed / head moved / skip rule / removed provider\n(no breaker trip)
    Pending --> Succeeded: probe() -> Succeeded\n(reset consecutive_timeouts)
    Pending --> FailedBenign: probe() -> FailedBenign\n(no breaker trip; refund same-window credits)
    Pending --> InProgress: probe() -> InProgress\n(set first_in_progress_at)
    Pending --> RateLimited: probe() -> RateLimited\n(trip breaker; refund same-window credits; cascade)
    Pending --> TimedOut: NoSignalYet & (now - dispatched_at) >= provider_timeout\n(consecutive_timeouts += 1; breaker at >= threshold; cascade)
    InProgress --> Evicted: PR closed / head moved / skip rule / removed provider
    InProgress --> Succeeded: probe() -> Succeeded
    InProgress --> RateLimited: probe() -> RateLimited
    InProgress --> FailedBenign: probe() -> FailedBenign
    InProgress --> TimedOut: (now - first_in_progress_at) >= hard_timeout_seconds\n(consecutive_timeouts += 1; breaker at >= threshold; cascade)
    RateLimited --> Pending: next eligible candidate dispatched
    TimedOut --> Pending: next eligible candidate dispatched
    RateLimited --> Exhausted: no candidate left
    TimedOut --> Exhausted: no candidate left
    Evicted --> [*]
    Succeeded --> [*]
    FailedBenign --> [*]
    Exhausted --> [*]
```

**Reconcile contract (every mutating pass):**
1. If `reconcile --repo <r> --pr <n>` finds no `PendingReceipt` for `n`, return `ReconcileAction::NoPending` with **zero** GitHub API calls.
2. If `receipt.provider` was removed from `config.providers`, evict as `EvictedRemovedProvider` (no breaker trip, no cascade).
3. Call `GET /repos/{owner}/{repo}/pulls/{n}` first: if closed/merged → `EvictedClosed`; if `pr.head_sha != receipt.sha` → `EvictedSuperseded`; if skip rules now match (converted to draft, `no-ai-review` label added, etc.) → `EvictedSkipped`. Never cascade or trip a breaker on evicted receipts.
4. If `receipt.remote_review_id` is `Some(id)`, call `adapter.fetch_remote_status(id, &rt)` once. Store `200`/`404` in `snapshot.remote_polls`; store transport error, `429`, `5xx`, or `401`/`403` in `snapshot.failed_remote_polls` (with warning).
5. Fetch `issue_comments` (`since = floor_whole_second(receipt.dispatched_at)`, walking from `Link: rel="last"` if `last > max_github_pages`), `reviews`, `check_runs` (for `receipt.sha`), and `commit_statuses` (for `receipt.sha`) once using `per_page=100`, capped at `routing.max_github_pages`. Set `snapshot.truncated = true` if any endpoint left unvisited pages.
6. **Late-completion check:** For any other provider `P` in `attempt_ledger[(pr, receipt.sha)].attempted_providers` currently holding a `CooldownKind::Timeout` cooldown, check if `P` has a matching `Succeeded` signal at `>= floor(ledger.created_at)` on `receipt.sha`. If so, clear `P`'s `Timeout` cooldown and reset `consecutive_timeouts = 0` (do not alter the active `receipt` or sticky order).
7. If `receipt.status == ReceiptStatus::Unconfirmed`: check `snapshot.issue_comments` for the trusted marker matching `(receipt.provider, receipt.sha, receipt.attempt)` — if found, populate `trigger_comment_id` and `dispatched_at = comment.created_at`, flip `status = Pending`. Proceed to `probe()`; if still `Unconfirmed` and `NoSignalYet` past `provider_timeout`, emit `UnconfirmedEvicted` (no breaker trip; remove provider from `attempted_providers` so one retry is allowed).
8. Call pure synchronous `adapter.probe(&receipt, &snapshot)`.
9. `provider_timeout = provider.timeout_seconds.unwrap_or(routing.timeout_seconds)`. Elapsed check: `now - receipt.dispatched_at >= provider_timeout` while `first_in_progress_at.is_none()`, else `now - first_in_progress_at >= routing.hard_timeout_seconds`.
10. **Incomplete-poll guard:** If `(snapshot.truncated || receipt.remote_review_id` is in `snapshot.failed_remote_polls`) and `probe()` returns `NoSignalYet`, return `DeferredPollIncomplete` (suppress normal `provider_timeout` breaker & cascade). Once `now - receipt.dispatched_at >= provider_timeout + routing.hard_timeout_seconds`, evict as `TimedOutPollIncompleteEvicted` (no breaker trip, **no cascade**, since true status was never reliably observed).
11. **Timeout breaker escalation:** Only explicit `RateLimited` trips an immediate cooldown. On timeout, increment `consecutive_timeouts` and cascade; trip `cooldown_kind = Some(CooldownKind::Timeout)` for `routing.timeout_cooldown_minutes` **only** when `consecutive_timeouts >= routing.timeout_breaker_threshold` (default `3`).
12. For `--all-pending`: iterate pending receipts sorted by `(dispatched_at, pr_number)` ascending, saving after each mutated PR (unless `--dry-run`). If `routing.retry_exhausted == true`, also check `attempt_ledger` entries with `exhausted_waiting == true && completed_provider.is_none()` and dispatch any whose PR is still open at that `sha` and now has at least one `Ready` provider.

## 5. GitHub HTTP Pagination, Rate Limits & Error Handling

* **Headers:** Every request sends `Accept: application/vnd.github+json`, `X-GitHub-Api-Version: <routing.github_api_version>` (default `2026-03-10`), `Authorization: Bearer <SECONDCHAIR_GITHUB_TOKEN>`, and `User-Agent: secondchair/<pkg_version>`.
* **Pagination:** Follow `Link` `rel="next"` up to `routing.max_github_pages`. For `issue_comments` (ordered ascending by ID), `list_recent_issue_comments` passes `since` when a lower bound exists and, if `Link: rel="last"` exceeds `max_github_pages`, walks backward from `rel="last"` for the remaining page budget so newest comments are always seen. Reject any `Link` URL (`next`/`last`/`prev`) whose `(scheme, host, port)` differs from `routing.github_api_base_url`. Disable automatic cross-host redirects on `reqwest::Client`.
* **Retries (`GET` + idempotent `PATCH /actions/variables/{name}` only):**
  * **Never** auto-retry `POST /issues/{n}/comments` or vendor review `POST`s on `5xx`/timeout (return `FailedTransient { ambiguous: true }`).
  * `429` or `403` with `X-RateLimit-Remaining: 0` or `Retry-After`: retry up to 3 times if wait `<= 15s`; otherwise fail immediately with `GitHubError::RateLimited`.
  * `500 | 502 | 503 | 504` or transport timeout: exponential backoff `250ms, 750ms, 1750ms`, max 3 retries.
  * Per-request timeout: `20s`; connect timeout: `10s`.
* **Fork PR lookup for `check_run` / `status`:** `reconcile --repo <r> --sha <sha>` matches active `pending_dispatches` where `receipt.sha == sha` (0 extra API calls) and falls back to `GET /repos/{owner}/{repo}/commits/{sha}/pulls` (`state == "open"`) when resolving fork PRs.

## 6. Error Taxonomy (`src/error.rs`)

| Error Type | Variants | Exit Code | Retryable? |
| :--- | :--- | :---: | :---: |
| `ValidationError` | `InvalidRepoSlug`, `InvalidSha`, `InvalidProviderName`, `InvalidResetDay`, `UnknownOverrideVendor`, `ShellCommandForbidden`, `InvalidTimeoutRange`, `DuplicateProviderName`, `ToneInstructionsTooLong`, `FileBackendRequiresExplicitPath` | `2` | No |
| `ConfigError` | `NotFound`, `Io`, `TomlParse`, `Validation(ValidationError)` | `2` | No |
| `StateError` | `Io`, `Lock`, `Serialize`, `Conflict`, `BudgetExceeded { bytes, max_bytes }`, `UnsupportedSchemaVersion(u32)`, `GitHub(GitHubError)` | `1` (or `5` if auth) | Only `GitHub` transient or `Conflict` (manual reload/re-run) |
| `GitHubError` | `Unauthorized`, `Forbidden { hint }`, `NotFound`, `RateLimited { reset_at }`, `HttpStatus { status, body_snippet }`, `Transport`, `CrossHostRedirect` | `5` (auth), `1` (other) | `RateLimited` / `5xx` / `Transport` |
| `AdapterError` | `MissingSecretEnv(String)`, `AuthRejected { status, reason }`, `UnsupportedMode`, `SubprocessSpawn`, `GitHub(GitHubError)`, `Http` | Skipped in cascade; `5` if all failed auth, else `1` | No |
| `SyncError` *(M3)* | `OverwriteRefused { path }`, `DriftDetected { paths }`, `Io`, `Render`, `Lockfile` | `3` (overwrite), `4` (drift), `1` (other) | No |
| `EngineError` | `Config`, `State`, `GitHub`, `AllExhausted`, `AllProvidersFailed`, `AuthFailed` | `6` (`AllExhausted` in `run` or `--fail-on-exhausted`), `7` (`AllProvidersFailed`), `5` (`AuthFailed`), else delegated | — |

## 7. Executable Intent (Invariants Enforced by Compiler, Lints & Tests)

| Invariant | Enforcement Mechanism |
| :--- | :--- |
| No `unsafe` code anywhere in crate | `#![forbid(unsafe_code)]` in `src/lib.rs` and `src/main.rs` |
| `probe()` performs zero async I/O or state mutation | Sync signature `fn probe(&self, &PendingReceipt, &PrActivitySnapshot) -> ProbeVerdict` |
| Adapters never touch `StateStore` | `AdapterRuntime` holds no `StateStore` |
| `RepoSlug`, `CommitSha`, `PrNumber`, `ProviderName`, `ResetDay` always valid | Private-field newtypes with `TryFrom` + `#[serde(try_from)]` (used in DTOs too, not just receipts) |
| Invalid provider-kind option combinations unrepresentable | `#[serde(tag = "kind")]` enum `ProviderConfig` with `#[serde(deny_unknown_fields)]` per variant |
| `[overrides.<vendor>]` rejects unknown keys *(M3)* | `BTreeMap<VendorConfigKind, serde_json::Value>` |
| Unknown config fields rejected | `#[serde(deny_unknown_fields)]` on every config struct (no `#[serde(flatten)]` combined with it) |
| Zero YAML parsing attack surface in v1 | TOML-only input; `serde-saphyr` *(M3)* enables `serialize` only |
| Secrets never printed in `Debug`, logs, or `State` | Custom redacted `Debug` on HTTP clients/`AdapterRuntime`; `api_key_env` holds env *names*; test asserts sentinel never leaks |
| Shell commands & unrelated env vars blocked | `Command::new(&argv[0]).env_clear()` + allowlist + shell denylist |
| Deterministic JSON/YAML key ordering | `serde_json` without `preserve_order` + `BTreeMap`; `clippy::disallowed_types` forbids `HashMap`/`HashSet` in `state` and `compiler` |
