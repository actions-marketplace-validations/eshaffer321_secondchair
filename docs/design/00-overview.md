# 00 — Overview, Positioning & Scope

> **Status:** Revised draft incorporating CodeRabbit CLI and Claude Opus architectural reviews (no implementation code written).  
> **Companion docs:** [01-architecture-and-contracts.md](01-architecture-and-contracts.md) · [02-config-and-compiler.md](02-config-and-compiler.md) · [03-state-concurrency-and-security.md](03-state-concurrency-and-security.md) · [04-adapters-cli-and-actions.md](04-adapters-cli-and-actions.md) · [05-adrs-and-open-questions.md](05-adrs-and-open-questions.md) · [06-roadmap-and-verification.md](06-roadmap-and-verification.md)

## 1. Problem

Teams and solo maintainers running AI pull-request reviewers (CodeRabbit, Greptile, cubic, Sourcery) alongside local review CLIs (`coderabbit`, `claude -p`) hit two recurring operational failures:

1. **Silent or noisy quota stalls:** Enabling one bot leaves PRs unreviewed when its rolling hourly, fair-use, or monthly credit limit trips. Enabling several bots simultaneously burns every vendor's quota on every push and floods PR threads with overlapping comments. Manually posting `@mention` fallback comments forgets cooldown windows and spams rate-limited bots.
2. **Configuration drift:** Every vendor uses a separate config format and schema (`.coderabbit.yaml`, `.greptile/config.json`, `cubic.yaml`, `.sourcery.yaml`, `REVIEW.md`). Keeping ignore globs, native auto-review suppression, strictness, and custom rules aligned by hand breaks down immediately.

## 2. Positioning

`secondchair` is a **Rust CLI, library crate, and reusable GitHub Action** that acts as:

- A **stateful, quota-aware failover router and circuit breaker** across configured AI GitHub PR review bots (`dispatch` / `reconcile`) and local synchronous review CLIs (`run`).
- A **unified config compiler** (`sync`, Milestone 3) that compiles one TOML spec (`.secondchair.toml`) into each enabled vendor's native config file with deterministic formatting and hash-verified drift/overwrite checking.

When the highest-priority reviewer reaches its documented hourly, rolling 7-day, fair-use, or monthly quota/credit limit, `secondchair` records the cooldown or billing-cycle exhaustion and routes subsequent reviews to the next healthy configured provider—without polling inside CI locks and without spamming dead `@mention` comments across PR threads.

## 3. Target Free-Tier & Plan Reality

Provider eligibility differs sharply across **public OSS repositories**, **private repositories**, and **local CLIs**. All figures below are **illustrative snapshots** verified on 2026-12-17 (see [05-adrs-and-open-questions.md](05-adrs-and-open-questions.md#3-live-verification-ledger) for sources and verification tags); always configure caps to match the repository's active plan.

| Provider (`kind`) | Public OSS Repos | Private Repos (Free / Starter) | Local CLI | Metering Shape & Scope |
| :--- | :--- | :--- | :--- | :--- |
| `coderabbit` (GitHub App / Web) | Full PR reviews free, subject to rolling hourly & fair-use limits | Free plan supports **PR summaries only**; full line-by-line PR reviews require a paid seat (or 14-day trial) | N/A (separate `coderabbit-cli` bucket) | Rolling hourly **per PR author** (paid: Essentials 5, Team 8, Advanced 10, Enterprise 12/hr; + optional paid usage add-on) |
| `coderabbit-cli` | Works on local checkout | Works on local checkout (same separate CLI/IDE bucket) | Browser OAuth locally; `--api-key` / `CODERABBIT_API_KEY` for headless auth (verify paid-seat requirement in M0.4). Free tier docs cite **3 reviews/hour** (one secondary snippet cites 1/hr) | Rolling hourly **per account** (independent from Web PR bucket) |
| `greptile` | Free for qualifying OSI-licensed non-commercial OSS | Starter plan: 1 active developer, 50 free credits/month (base = 1 credit; plus = 3; apex = 10) | N/A | Monthly credit pool (**org/account-wide**; configure per-repo `monthly_cap` share in v0.1) |
| `cubic` | Free for public repos (fair-use limits) | Starter plan: ~20 PR reviews/month | N/A | Monthly cap (**org-wide** on Starter; per-seat paid) |
| `sourcery` | Open Source plan: free, 10,000 lines/month | **No ongoing free tier** — 14-day free trial of paid plans (Team starts at 40k lines/dev/mo) | Separate CLI (not wrapped in v1; usable via `command`) | Monthly reviewed lines (per org/dev) |
| `command` | Local-only in v1 | Local-only in v1 | Any non-shell executable (e.g., `claude -p`) | Caller-defined optional caps |

**Design consequence:** Every adapter is modular and optional. A maintainer can run `[coderabbit, greptile]` in CI and `[coderabbit-cli, claude-local]` locally without enabling or paying for unused vendors. Note that v0.1 CI state is **per repository**, so `monthly_cap` for org-wide pools (`greptile`, `cubic`) is a per-repo budget; `breaker_scope = "provider+author"` handles per-author limits (`coderabbit`).

## 4. Milestone Scope

| Milestone | Target Release | Scope Summary |
| :--- | :--- | :--- |
| **Milestone 0** | Pre-code gate | Empirical pre-flight spike outside the crate: settle `UNVERIFIED` vendor behavior (latency distributions, metered identity, PAT vs. App `@mention`, line-2 marker parsing, ID monotonicity, Claude `-p` flags), capture live JSON fixtures, verify `secondchair` 404 on crates.io API, smoke-test `musl` compilation. |
| **Milestone 1A** | `v0.1.0-alpha.1` | Thin vertical slice (zero GitHub): domain types, TOML config (`.secondchair.toml`), state/quota/4-step compaction, `FileStateStore` (mandatory `File::lock` reservation), subprocess runner (`env_clear()` allowlist), `coderabbit-cli` + `command`, `run`/`status`/`reset` CLI. |
| **Milestone 1B** | `v0.1.0` | PR flow: GitHub client + `GithubActionsVarStore`, markers/probe helpers/duration parser, `Engine::dispatch` & `Engine::reconcile`, **`coderabbit`** and **`greptile`** PR adapters, `init` (with native auto-review detection & rendered bot allowlist), `action.yml` + release workflow, plus a live sandbox canary run. |
| **Milestone 2** | `v0.1.1` | Secondary PR adapters: **`cubic`** (`@cubic-dev-ai review this PR`) and **`sourcery`** (`@sourcery-ai` + `Sourcery review` status) with fixtures and `wiremock` tests. |
| **Milestone 3** | `v0.2.0` | Unified config compiler (unconditional in crate, adds `serde-saphyr` for YAML emission): `secondchair sync [--check] [--dry-run] [--force] [--backup]`, `[triggers.vendor_native]`, `[overrides.<vendor>]`, `VendorConfigKind` deduplication, deterministic serialization, `.secondchair/sync.lock` hash manifest. |

## 5. Explicit Non-Goals

`secondchair` will **not**:

1. Run as a hosted SaaS service, webhook HTTP daemon, or persistent database server.
2. Support GitLab, Bitbucket, Gitea, Forgejo, or non-GitHub forges in v1.
3. Ship a web dashboard, billing UI, SaaS analytics, or outbound telemetry/phone-home service.
4. Merge, deduplicate, suppress, rank, or rewrite inline review comments across vendors, or aggregate SARIF reports.
5. Rotate across multiple accounts, pool credentials, forge identities, or circumvent vendor Terms of Service or rate limits.
6. Silently edit or overwrite user-authored files—especially `CLAUDE.md` or vendor config files that differ from `.secondchair/sync.lock`.
7. Check out or execute untrusted pull-request head code in CI (all subprocess providers are **strictly local-only** in v1), or execute arbitrary shell strings (`sh -c`).
8. Block/sleep inside a GitHub Actions job waiting for an asynchronous AI review to finish.
9. Manage vendor dashboards, GitHub App installations, or secrets (it prints concise, non-automatable instructions during `init`).
10. Automatically switch to paid over-limit credit modes (e.g., it will never append `--use-credits` to `@coderabbitai review` unless explicitly configured in `mention_command`).
11. Ship prebuilt Windows release binaries or support YAML as an *input* format for `.secondchair.toml` in v1 (Linux and macOS are the supported v1 targets; Windows paths/shell denylist are best-effort for local `cargo install` only).
12. Maintain an org-wide GitHub Actions variable store in v0.1 (CI state is per repository).

## 6. Glossary

| Term | Meaning |
| :--- | :--- |
| **Adapter** | A stateless implementation of `ReviewAdapter` for one provider instance. Owns zero state-store I/O, zero cascade loops, and zero HTTP inside `probe()`. |
| **Attempt** | 1-based dispatch index for a `(pr_number, sha)` pair (`1` on first dispatch for that SHA, incremented on each cascade or re-dispatch of that SHA, reset to `1` on a new SHA). |
| **Attempt ledger** | Bounded list of `(pr_number, sha, attempted_providers, completed_provider, exhausted_waiting, exhausted_notified, created_at, updated_at)` records preventing duplicate triggers, deriving the sticky provider, and tracking exhausted PRs eligible for retry. |
| **Breaker scope** | Whether temporary cooldowns (`RollingWindow`, `FairUse`, `Timeout`) apply per `provider` (repo-wide) or per `provider+author` (keyed by lowercased PR author login). `BillingCycle` exhaustion is always provider-wide. |
| **Cascade** | Advancing from a provider that returned `RateLimited`, timed out during `reconcile`, or errored with `AdapterError` / `FailedBenign` / confirmed `FailedTransient` to the next healthy, unattempted provider in priority order. |
| **Circuit breaker** | Per-provider (or per-provider+author) health (`Ready`, `Cooldown`, `Exhausted`, `Disabled`) computed from stored timestamps (`cooldown_until`, `exhausted_until`, `author_cooldowns`) and rolling/monthly counters. |
| **Dispatch** | Selecting one eligible PR provider for `(pr_number, live_head_sha)`, invoking `trigger()`, and recording a `PendingReceipt`. |
| **Marker** | Machine-readable HTML comment `<!-- secondchair:v1 provider=<name> sha=<head_sha> attempt=<n> -->` embedded in comments posted by `secondchair`. Trusted only after verifying comment author identity. |
| **Pending receipt** | Active in-flight `PendingReceipt` (`status: Pending | Unconfirmed`) stored in state for at most one `(provider, sha)` per open PR. |
| **Provider** | A configured entry in `[[providers]]` identified by a unique `name` (e.g., `coderabbit-us`) and a `kind` (e.g., `coderabbit`). |
| **Reconcile** | Checking live PR metadata (`GET /pulls/{n}`), pre-fetching a `PrActivitySnapshot`, calling `probe()` on the active `PendingReceipt`, and settling state. |
| **Sticky provider** | Derived from the newest `AttemptLedgerEntry` for a PR with `completed_provider.is_some()`; promoted to first candidate on subsequent pushes while healthy. |
| **Superseded SHA** | A `PendingReceipt` whose `sha != current_head_sha`; evicted cleanly without tripping the provider's circuit breaker. |
| **VendorConfigKind** | *(M3)* Canonical config-file identity (`coderabbit`, `cubic`, `greptile`, `sourcery`, `claude`). Multiple adapters (e.g., `coderabbit` and `coderabbit-cli`) map to the same kind so `sync` emits one file. |
