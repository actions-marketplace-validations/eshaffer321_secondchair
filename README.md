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

**Early development — Milestone 1A (Slice 1A.1).**

Currently implemented:
- Crate skeleton (Rust Edition `2024`, MSRV `1.89`, `#![forbid(unsafe_code)]`, `clippy::disallowed_types` for `HashMap`/`HashSet`).
- Validated domain newtypes (`RepoSlug`, `CommitSha`, `PrNumber`, `ProviderName`, `BucketId`, `ResetDay`) and `NonZeroU32` quota-cap bounds (`1..=1_000_000`).
- Two-file TOML-only configuration schemas and trust split:
  - Trusted `UserConfig` (`$XDG_CONFIG_HOME/secondchair/config.toml`, fallback `~/.config/secondchair/config.toml`, Windows `%APPDATA%\secondchair\config.toml`) holding executable local profiles (`coderabbit-cli`, `command`), quota caps, and optional `state_file`.
  - Semi-trusted `RepoConfig` (`.secondchair.toml`) accepting only `[local].profiles` profile IDs in M1A and rejecting executable fields (`argv`, `env_passthrough`, `api_key_env`, `state_file`).
- Shell denylist guardrail for `argv[0]` in local user profiles.

Not yet implemented: local quota math/state locking (Slice 1A.2), subprocess runner and local adapters (Slice 1A.3), the CLI binary (Slice 1A.4), PR routing engine and GitHub Action (Milestone 1B), secondary PR adapters (Milestone 2), and the `sync` config compiler (Milestone 3). See [`docs/design/06-roadmap-and-verification.md`](docs/design/06-roadmap-and-verification.md) for the full roadmap.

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
cargo clippy --all-targets -- -D warnings
cargo test
```

## Design Documentation

- [`00-overview.md`](docs/design/00-overview.md) — Overview, positioning, and scope
- [`01-architecture-and-contracts.md`](docs/design/01-architecture-and-contracts.md) — Architecture, dependencies, and internal contracts
- [`02-config-and-compiler.md`](docs/design/02-config-and-compiler.md) — Configuration schema and unified config compiler
- [`03-state-concurrency-and-security.md`](docs/design/03-state-concurrency-and-security.md) — State, concurrency, quota math, and security
- [`04-adapters-cli-and-actions.md`](docs/design/04-adapters-cli-and-actions.md) — Adapters, CLI, GitHub Actions, and distribution
- [`05-adrs-and-open-questions.md`](docs/design/05-adrs-and-open-questions.md) — ADRs, design forks, and live verification ledger
- [`06-roadmap-and-verification.md`](docs/design/06-roadmap-and-verification.md) — Roadmap, slices, and verification plan
