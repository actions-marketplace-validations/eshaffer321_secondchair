//! Normalized, HTTP-free GitHub REST DTOs.
//!
//! Only lightweight value types referenced by [`crate::pr::PrEvidence`] are
//! defined in Slice 1B.1. The dual-token client traits (`GitHubReadClient`,
//! `GitHubWriteClient`), `reqwest` implementation (`client.rs`), retry/header
//! parsing (`retry.rs`), and marker formatting/parsing are deferred to
//! Slice 1B.2 so Slice 1B.1 stays completely free of `reqwest` and network I/O.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::types::CommitSha;

/// Normalized GitHub user or bot actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhActor {
    pub id: u64,
    pub login: String,
    #[serde(rename = "type")]
    pub user_type: String,
}

/// Normalized GitHub App attribution attached to comments or check runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhApp {
    pub id: u64,
    pub slug: String,
}

/// Normalized GitHub issue / PR timeline comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhIssueComment {
    pub id: u64,
    pub body: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub user: Option<GhActor>,
    #[serde(default)]
    pub performed_via_github_app: Option<GhApp>,
}

/// Normalized GitHub pull request review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhPullReview {
    pub id: u64,
    pub user: Option<GhActor>,
    pub state: String,
    pub body: String,
    pub commit_id: Option<CommitSha>,
    pub submitted_at: Option<DateTime<Utc>>,
}

/// Normalized GitHub check run for a commit.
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

/// Normalized GitHub commit status entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhCommitStatus {
    pub id: u64,
    pub sha: CommitSha,
    pub state: String,
    pub context: String,
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub creator: Option<GhActor>,
}
