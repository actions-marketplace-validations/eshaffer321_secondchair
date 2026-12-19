//! `.secondchair/sync.lock` SHA-256 manifest and overwrite/symlink-safe atomic
//! writes (`02 §6.3`, ADR-012, Fork 10).
//!
//! Safety guarantees:
//! - Deterministic manifest JSON (`schema_version = 1`, `BTreeMap`-sorted
//!   `files`, 2-space indent, LF endings, single trailing `\n`). Rejects
//!   unknown fields, unsupported `schema_version`, invalid digests, path
//!   traversal (`..`), absolute paths, Windows separators, and paths inside
//!   `.secondchair/`.
//! - Symlink & canonical-containment checks via `symlink_metadata` and
//!   `canonicalize` across every parent directory within `repo_root`, every
//!   target path, `.secondchair`, `.secondchair/sync.lock`, and (when pruning)
//!   every obsolete target. *(Because `Cargo.toml` does not enable `rustix/fs`
//!   dirfd primitives, pure-`std` checks plus Unix `(dev, ino)` directory
//!   tracking narrow but cannot eliminate a concurrent kernel pathname race
//!   between the final check and `rename`.)*
//! - Full pre-flight verification (including pruning digest checks) **before**
//!   creating directories, writing backups, or persisting any file.
//! - Exclusive backups via `OpenOptions::new().write(true).create_new(true)`
//!   (`<path>.bak.<unix>`, retrying `.1`, `.2`, … on `AlreadyExists`).
//! - Staged writes (`NamedTempFile` in target directory, mode `0o644` on Unix,
//!   `sync_all()`, atomic `persist()`), writing `.secondchair/sync.lock`
//!   **last** so an interrupted sync recovers cleanly on re-run with
//!   `force = true`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use crate::clock::Clock;
use crate::compiler::{PlannedTarget, SyncApplyOptions, SyncReport, VendorConfigKind};
use crate::config::{REPO_CONFIG_FILENAME, deserialize_table_only};
use crate::error::SyncError;
use crate::pr::state::deserialize_unique_btree_map;

/// Supported `schema_version` for `.secondchair/sync.lock`.
pub const SYNC_LOCK_SCHEMA_VERSION: u32 = 1;

/// Directory holding `.secondchair/sync.lock` relative to `repo_root`.
pub const SYNC_LOCK_DIR: &str = ".secondchair";

/// Repo-relative POSIX path to the sync manifest.
pub const SYNC_LOCK_RELATIVE_PATH: &str = ".secondchair/sync.lock";

/// Maximum lockfile byte size accepted when reading `.secondchair/sync.lock` (1 MiB).
const MAX_LOCKFILE_BYTES: u64 = 1024 * 1024;

/// Maximum target file byte size accepted when hashing or backing up existing
/// vendor config files (10 MiB, matching local subprocess stream caps).
const MAX_TARGET_BYTES: u64 = 10 * 1024 * 1024;

/// Unix file mode applied to newly generated vendor configs and `sync.lock`.
/// (Backups preserve the original file's mode bits intersected with `umask`.)
#[cfg(unix)]
const GENERATED_FILE_MODE: u32 = 0o644;

/// Validated `.secondchair/sync.lock` manifest (`02 §6.3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawSyncLockfile")]
pub struct SyncLockfile {
    pub schema_version: u32,
    pub files: BTreeMap<String, String>,
}

impl Default for SyncLockfile {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncLockfile {
    /// Creates an empty version-1 lockfile manifest.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            schema_version: SYNC_LOCK_SCHEMA_VERSION,
            files: BTreeMap::new(),
        }
    }

    /// Parses and validates a [`SyncLockfile`] from JSON with sanitized errors.
    pub fn from_json_str(path: Option<&Path>, input: &str) -> Result<Self, SyncError> {
        let raw: RawSyncLockfile = serde_json::from_str(input).map_err(|err| {
            SyncError::from_lockfile_json_error(path.map(Path::to_path_buf), &err)
        })?;
        Self::try_from(raw)
            .map_err(|message| SyncError::lockfile(path.map(Path::to_path_buf), message))
    }

    /// Validates `schema_version`, every relative key (must be one of the
    /// canonical [`VendorConfigKind`] output paths), and every SHA-256 digest.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != SYNC_LOCK_SCHEMA_VERSION {
            return Err("unsupported sync lockfile schema_version (expected 1)");
        }
        for (rel_path, digest) in &self.files {
            validate_relative_target_path(rel_path)?;
            if VendorConfigKind::from_relative_path(rel_path).is_none() {
                return Err("sync lockfile contains an unmanaged target path");
            }
            if !is_valid_sha256_digest(digest) {
                return Err(
                    "invalid SHA-256 digest in sync lockfile (expected `sha256:<64 lowercase hex>`)",
                );
            }
        }
        Ok(())
    }

    /// Serializes the lockfile deterministically (2-space indent, sorted
    /// `BTreeMap` keys, LF line endings, single trailing `\n`).
    pub fn to_json_string(&self) -> Result<String, SyncError> {
        self.validate().map_err(|message| {
            SyncError::lockfile(Some(PathBuf::from(SYNC_LOCK_RELATIVE_PATH)), message)
        })?;
        let mut rendered = serde_json::to_string_pretty(self).map_err(|_| SyncError::Render {
            path: PathBuf::from(SYNC_LOCK_RELATIVE_PATH),
            message: "failed to serialize sync lockfile as JSON",
        })?;
        rendered.push('\n');
        Ok(rendered)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSyncLockfileFields {
    schema_version: u32,
    #[serde(deserialize_with = "deserialize_unique_btree_map")]
    files: BTreeMap<String, String>,
}

/// Wrapper enforcing a JSON object (rejecting Serde's positional sequence form
/// such as `[1, {}]`) for both `SyncLockfile::from_json_str` and direct
/// `serde_json::from_str::<SyncLockfile>`.
struct RawSyncLockfile(RawSyncLockfileFields);

impl<'de> Deserialize<'de> for RawSyncLockfile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_table_only(deserializer).map(Self)
    }
}

impl TryFrom<RawSyncLockfile> for SyncLockfile {
    type Error = &'static str;

    fn try_from(raw: RawSyncLockfile) -> Result<Self, Self::Error> {
        let lockfile = Self {
            schema_version: raw.0.schema_version,
            files: raw.0.files,
        };
        lockfile.validate()?;
        Ok(lockfile)
    }
}

/// Computes `sha256:<64 lowercase hex>` for `bytes`.
#[must_use]
pub fn sha256_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity("sha256:".len() + 64);
    out.push_str("sha256:");
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Returns `true` if `digest` matches `^sha256:[0-9a-f]{64}$`.
#[must_use]
pub fn is_valid_sha256_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates a repo-relative POSIX target path used in [`SyncLockfile`] and
/// [`PlannedTarget`].
///
/// Rejects empty paths, control characters / NUL bytes, Windows `\` separators,
/// `:` (Windows drive prefixes and NTFS alternate data streams), leading or
/// trailing `/`, empty segments (`//`), `.` and `..` segments, absolute paths,
/// `.secondchair.toml`, and paths under `.secondchair/` or `.git/` (ASCII
/// case-insensitive).
pub fn validate_relative_target_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("target path must not be empty");
    }
    if path.chars().any(|c| c == '\0' || c.is_control()) {
        return Err("target path must not contain control or NUL characters");
    }
    if path.contains('\\') {
        return Err("target path must use POSIX `/` separators, not `\\`");
    }
    let bytes = path.as_bytes();
    if bytes.first() == Some(&b'/') || bytes.last() == Some(&b'/') {
        return Err("target path must be relative and must not end with `/`");
    }
    if path.contains(':') {
        return Err("target path must not contain `:`");
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("target path must not contain empty, `.`, or `..` segments");
        }
    }
    let as_path = Path::new(path);
    if as_path.is_absolute()
        || !as_path
            .components()
            .all(|comp| matches!(comp, Component::Normal(_)))
    {
        return Err("target path must contain only normal relative segments");
    }
    let first = path.split('/').next().unwrap_or("");
    if first.eq_ignore_ascii_case(SYNC_LOCK_DIR) {
        return Err("target path must not reside inside `.secondchair/`");
    }
    if first.eq_ignore_ascii_case(".git") {
        return Err("target path must not reside inside `.git/`");
    }
    if path.eq_ignore_ascii_case(REPO_CONFIG_FILENAME) {
        return Err("target path must not name `.secondchair.toml`");
    }
    Ok(())
}

/// Read-only status/drift check for `targets` against `repo_root` and
/// `.secondchair/sync.lock` (`02 §6.3`).
///
/// Performs zero filesystem writes and returns:
/// - `Ok(())` when every target exists on disk and matches both the lockfile
///   and the desired rendered bytes.
/// - `Err(SyncError::SymlinkRefused { .. })` (exit `3`) if `.secondchair`,
///   `.secondchair/sync.lock`, any target, or any parent directory within
///   `repo_root` is a symlink or escapes `repo_root`.
/// - `Err(SyncError::OverwriteRefused { .. })` (exit `3`) if any existing
///   target is unmanaged (absent from `sync.lock`), hand-edited (digest differs
///   from `sync.lock`), or replaced by a non-regular file.
/// - `Err(SyncError::DriftDetected { paths })` (exit `4`) if one or more
///   targets are missing or their clean lockfile-matched contents differ from
///   `targets` (in sorted deterministic order).
/// - `Err(SyncError::Lockfile { .. })` / `Err(SyncError::Io { .. })` /
///   `Err(SyncError::Render { .. })` (exit `1`) on malformed lockfile, I/O
///   errors, or invalid/duplicate `targets`.
pub fn check_targets(repo_root: &Path, targets: &[PlannedTarget]) -> Result<(), SyncError> {
    let canonical_root = canonicalize_repo_root(repo_root)?;
    let ordered = order_and_validate_targets(targets)?;

    // Inspect lockfile and all target paths before hashing so path-type/symlink
    // failures take precedence over unmanaged/edited files and drift (both
    // `SymlinkRefused` and `OverwriteRefused` exit `3` with zero writes).
    let mut tracked_dirs = BTreeMap::new();
    let (lockfile, _existed) =
        load_existing_lockfile(repo_root, &canonical_root, &mut tracked_dirs)?;

    let mut inspected = Vec::with_capacity(ordered.len());
    for (rel, target) in &ordered {
        let state = inspect_rel_path(repo_root, &canonical_root, rel, &mut tracked_dirs)?;
        inspected.push((*rel, *target, state));
    }

    let mut first_overwrite: Option<PathBuf> = None;
    let mut drifted = Vec::new();
    for (rel, target, state) in inspected {
        match state {
            TargetFileState::Missing(_) => {
                drifted.push(PathBuf::from(rel));
            }
            TargetFileState::ExistingFile(abs_path) => {
                let verified = read_target_file(&abs_path)?;
                let disk_digest = sha256_digest(&verified.bytes);
                match lockfile.files.get(rel) {
                    Some(recorded) if recorded == &disk_digest => {
                        let desired_digest = sha256_digest(target.contents.as_bytes());
                        if disk_digest != desired_digest {
                            drifted.push(PathBuf::from(rel));
                        }
                    }
                    _ => {
                        if first_overwrite.is_none() {
                            first_overwrite = Some(abs_path);
                        }
                    }
                }
            }
        }
    }

    if let Some(path) = first_overwrite {
        return Err(SyncError::OverwriteRefused { path });
    }
    if !drifted.is_empty() {
        return Err(SyncError::DriftDetected { paths: drifted });
    }
    Ok(())
}

/// Applies `targets` under `repo_root` safely using `.secondchair/sync.lock`
/// (`02 §6.3`).
pub fn apply_targets(
    repo_root: &Path,
    targets: &[PlannedTarget],
    options: SyncApplyOptions,
    clock: &dyn Clock,
) -> Result<SyncReport, SyncError> {
    apply_targets_inner(
        repo_root,
        targets,
        options,
        clock,
        #[cfg(any(test, feature = "test-support"))]
        None,
    )
}

/// Test-only callback invoked after each target is atomically persisted
/// (`(persisted_count_1_based, relative_path)`), allowing integration tests to
/// simulate an interrupted sync before `.secondchair/sync.lock` is updated.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub type AfterPersistHook<'a> = &'a mut dyn FnMut(usize, &str) -> Result<(), SyncError>;

/// Test-only entry point exposing [`AfterPersistHook`] for interrupted-write
/// recovery tests.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn apply_targets_with_hook_for_tests(
    repo_root: &Path,
    targets: &[PlannedTarget],
    options: SyncApplyOptions,
    clock: &dyn Clock,
    after_target_persist: AfterPersistHook<'_>,
) -> Result<SyncReport, SyncError> {
    apply_targets_inner(
        repo_root,
        targets,
        options,
        clock,
        Some(after_target_persist),
    )
}

struct PendingWrite<'a> {
    rel: &'a str,
    abs_path: PathBuf,
    contents: &'a [u8],
    existed: bool,
    backup_source: Option<VerifiedFile>,
}

struct PendingPrune {
    rel: String,
    abs_path: PathBuf,
    expected_digest: String,
}

fn apply_targets_inner(
    repo_root: &Path,
    targets: &[PlannedTarget],
    options: SyncApplyOptions,
    clock: &dyn Clock,
    #[cfg(any(test, feature = "test-support"))] mut after_target_persist: Option<
        AfterPersistHook<'_>,
    >,
) -> Result<SyncReport, SyncError> {
    let canonical_root = canonicalize_repo_root(repo_root)?;
    let ordered = order_and_validate_targets(targets)?;

    // --- Phase 1: Full read-only pre-flight before creating dirs or writing files ---
    let mut tracked_dirs = BTreeMap::new();
    let (existing_lockfile, lockfile_existed) =
        load_existing_lockfile(repo_root, &canonical_root, &mut tracked_dirs)?;

    let mut inspected_targets = Vec::with_capacity(ordered.len());
    for (rel, target) in &ordered {
        let state = inspect_rel_path(repo_root, &canonical_root, rel, &mut tracked_dirs)?;
        inspected_targets.push((*rel, *target, state));
    }

    // Identify obsolete entries recorded in the existing lockfile.
    let target_keys: BTreeSet<&str> = ordered.keys().copied().collect();
    let obsolete_entries: Vec<(&str, &str)> = existing_lockfile
        .files
        .iter()
        .filter(|(rel, _)| !target_keys.contains(rel.as_str()))
        .map(|(rel, digest)| (rel.as_str(), digest.as_str()))
        .collect();

    let mut to_prune = Vec::new();
    let mut already_missing_obsolete = Vec::new();
    let mut obsolete_kept = Vec::new();
    let mut warnings = Vec::new();

    if options.prune {
        // Check symlinks on obsolete entries before reading/hashing.
        for &(rel, recorded_digest) in &obsolete_entries {
            match inspect_rel_path(repo_root, &canonical_root, rel, &mut tracked_dirs)? {
                TargetFileState::Missing(_) => {
                    already_missing_obsolete.push(rel.to_owned());
                }
                TargetFileState::ExistingFile(abs_path) => {
                    to_prune.push(PendingPrune {
                        rel: rel.to_owned(),
                        abs_path,
                        expected_digest: recorded_digest.to_owned(),
                    });
                }
            }
        }
    } else {
        for &(rel, _) in &obsolete_entries {
            obsolete_kept.push(rel.to_owned());
            warnings.push(format!(
                "obsolete managed target `{rel}` is no longer emitted; leaving on disk (re-run with `--prune` to remove)"
            ));
        }
    }

    let mut pending_writes = Vec::new();
    let mut unchanged = Vec::new();
    let mut new_files = BTreeMap::new();

    for (rel, target, state) in inspected_targets {
        let desired_bytes = target.contents.as_bytes();
        let desired_digest = sha256_digest(desired_bytes);
        new_files.insert(rel.to_owned(), desired_digest.clone());

        match state {
            TargetFileState::Missing(abs_path) => {
                pending_writes.push(PendingWrite {
                    rel,
                    abs_path,
                    contents: desired_bytes,
                    existed: false,
                    backup_source: None,
                });
            }
            TargetFileState::ExistingFile(abs_path) => {
                let verified = read_target_file(&abs_path)?;
                let disk_digest = sha256_digest(&verified.bytes);
                let matches_lock = existing_lockfile
                    .files
                    .get(rel)
                    .is_some_and(|recorded| recorded == &disk_digest);
                if !matches_lock && !options.force {
                    return Err(SyncError::OverwriteRefused { path: abs_path });
                }
                if disk_digest == desired_digest {
                    unchanged.push(rel.to_owned());
                } else {
                    pending_writes.push(PendingWrite {
                        rel,
                        abs_path,
                        contents: desired_bytes,
                        existed: true,
                        backup_source: (options.force && options.backup).then_some(verified),
                    });
                }
            }
        }
    }

    // Verify every obsolete file scheduled for pruning still matches its lock
    // digest (even when `force = true`: never delete a hand-edited obsolete file).
    for item in &to_prune {
        let verified = read_target_file(&item.abs_path)?;
        let disk_digest = sha256_digest(&verified.bytes);
        if disk_digest != item.expected_digest {
            return Err(SyncError::OverwriteRefused {
                path: item.abs_path.clone(),
            });
        }
    }

    // Preserve unpruned obsolete lock entries so a later `--prune` can verify them.
    if !options.prune {
        for &(rel, recorded_digest) in &obsolete_entries {
            new_files.insert(rel.to_owned(), recorded_digest.to_owned());
        }
    }

    // --- Phase 2: Ensure parent dirs and stage all target writes ---
    // Declared BEFORE staged `NamedTempFile`s so temp files drop before
    // `CreatedDirsGuard::drop` removes any empty directories we created.
    let mut dir_guard = CreatedDirsGuard::new();
    let mut staged = Vec::with_capacity(pending_writes.len());

    for item in pending_writes {
        ensure_parent_dirs(
            repo_root,
            &canonical_root,
            item.rel,
            &mut tracked_dirs,
            &mut dir_guard,
        )?;
        verify_parent_dirs(item.rel, &tracked_dirs)?;
        ensure_target_not_symlink(&item.abs_path)?;
        let tmp = stage_temp_file(&item.abs_path, item.contents)?;
        staged.push((item, tmp));
    }

    // --- Phase 3: Create exclusive backups before replacing differing targets ---
    let mut backups = Vec::new();
    if options.force && options.backup {
        let unix_ts = clock.now().timestamp().max(0);
        for (item, _) in &staged {
            if let Some(ref src) = item.backup_source {
                verify_parent_dirs(item.rel, &tracked_dirs)?;
                let backup_rel =
                    create_backup_file(repo_root, &item.abs_path, item.rel, src, unix_ts)?;
                backups.push(backup_rel);
            }
        }
    }

    // --- Phase 4: Atomically persist each staged target ---
    let mut written = Vec::with_capacity(staged.len());
    for (item, tmp) in staged {
        verify_parent_dirs(item.rel, &tracked_dirs)?;
        ensure_target_not_symlink(&item.abs_path)?;
        if item.existed || options.force {
            tmp.persist(&item.abs_path).map_err(|err| SyncError::Io {
                path: item.abs_path.clone(),
                source: err.error,
            })?;
        } else {
            tmp.persist_noclobber(&item.abs_path).map_err(|err| {
                if err.error.kind() == ErrorKind::AlreadyExists {
                    SyncError::OverwriteRefused {
                        path: item.abs_path.clone(),
                    }
                } else {
                    SyncError::Io {
                        path: item.abs_path.clone(),
                        source: err.error,
                    }
                }
            })?;
        }
        if let Some(parent) = item.abs_path.parent() {
            sync_parent_dir(parent);
        }
        written.push(item.rel.to_owned());

        #[cfg(any(test, feature = "test-support"))]
        if let Some(hook) = after_target_persist.as_deref_mut() {
            hook(written.len(), item.rel)?;
        }
    }

    // --- Phase 5: Prune verified obsolete targets ---
    let mut pruned = Vec::with_capacity(to_prune.len());
    for item in to_prune {
        verify_parent_dirs(&item.rel, &tracked_dirs)?;
        match inspect_rel_path(repo_root, &canonical_root, &item.rel, &mut tracked_dirs)? {
            TargetFileState::Missing(_) => {
                already_missing_obsolete.push(item.rel);
            }
            TargetFileState::ExistingFile(abs_path) => {
                let verified = read_target_file(&abs_path)?;
                if sha256_digest(&verified.bytes) != item.expected_digest {
                    return Err(SyncError::OverwriteRefused { path: abs_path });
                }
                match fs::remove_file(&abs_path) {
                    Ok(()) => {
                        if let Some(parent) = abs_path.parent() {
                            sync_parent_dir(parent);
                        }
                        pruned.push(item.rel);
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        already_missing_obsolete.push(item.rel);
                    }
                    Err(source) => {
                        return Err(SyncError::Io {
                            path: abs_path,
                            source,
                        });
                    }
                }
            }
        }
    }
    for rel in already_missing_obsolete {
        warnings.push(format!(
            "obsolete managed target `{rel}` is already absent; removing from `{SYNC_LOCK_RELATIVE_PATH}`"
        ));
    }

    // --- Phase 6: Write `.secondchair/sync.lock` LAST (atomically) ---
    let new_lockfile = SyncLockfile {
        schema_version: SYNC_LOCK_SCHEMA_VERSION,
        files: new_files,
    };
    let should_write_lockfile =
        new_lockfile != existing_lockfile || (!lockfile_existed && !new_lockfile.files.is_empty());
    if should_write_lockfile {
        let rendered = new_lockfile.to_json_string()?;
        ensure_parent_dirs(
            repo_root,
            &canonical_root,
            SYNC_LOCK_RELATIVE_PATH,
            &mut tracked_dirs,
            &mut dir_guard,
        )?;
        let lockfile_abs = repo_root.join(SYNC_LOCK_DIR).join("sync.lock");
        verify_parent_dirs(SYNC_LOCK_RELATIVE_PATH, &tracked_dirs)?;
        ensure_target_not_symlink(&lockfile_abs)?;
        let tmp = stage_temp_file(&lockfile_abs, rendered.as_bytes())?;
        verify_parent_dirs(SYNC_LOCK_RELATIVE_PATH, &tracked_dirs)?;
        ensure_target_not_symlink(&lockfile_abs)?;
        tmp.persist(&lockfile_abs).map_err(|err| SyncError::Io {
            path: lockfile_abs.clone(),
            source: err.error,
        })?;
        if let Some(parent) = lockfile_abs.parent() {
            sync_parent_dir(parent);
        }
    }

    dir_guard.commit();

    Ok(SyncReport {
        enabled: true,
        written,
        unchanged,
        backups,
        pruned,
        obsolete_kept,
        warnings,
    })
}

fn canonicalize_repo_root(repo_root: &Path) -> Result<PathBuf, SyncError> {
    let canonical = fs::canonicalize(repo_root).map_err(|source| SyncError::Io {
        path: repo_root.to_path_buf(),
        source,
    })?;
    let meta = fs::metadata(&canonical).map_err(|source| SyncError::Io {
        path: repo_root.to_path_buf(),
        source,
    })?;
    if !meta.is_dir() {
        return Err(SyncError::Io {
            path: repo_root.to_path_buf(),
            source: std::io::Error::new(
                ErrorKind::NotADirectory,
                "repository root is not a directory",
            ),
        });
    }
    Ok(canonical)
}

fn order_and_validate_targets(
    targets: &[PlannedTarget],
) -> Result<BTreeMap<&str, &PlannedTarget>, SyncError> {
    let mut ordered = BTreeMap::new();
    for target in targets {
        let rel = target.relative_path.as_str();
        validate_relative_target_path(rel).map_err(|message| SyncError::Render {
            path: PathBuf::from(rel),
            message,
        })?;
        if rel != target.vendor.relative_path() {
            return Err(SyncError::Render {
                path: PathBuf::from(rel),
                message: "target path does not match canonical vendor output path",
            });
        }
        if ordered.insert(rel, target).is_some() {
            return Err(SyncError::Render {
                path: PathBuf::from(rel),
                message: "duplicate target path in sync plan",
            });
        }
    }
    Ok(ordered)
}

fn load_existing_lockfile(
    repo_root: &Path,
    canonical_root: &Path,
    tracked_dirs: &mut BTreeMap<String, TrackedDir>,
) -> Result<(SyncLockfile, bool), SyncError> {
    match inspect_rel_path(
        repo_root,
        canonical_root,
        SYNC_LOCK_RELATIVE_PATH,
        tracked_dirs,
    )? {
        TargetFileState::Missing(_) => Ok((SyncLockfile::new(), false)),
        TargetFileState::ExistingFile(abs_path) => {
            let verified = read_verified_bounded(&abs_path, MAX_LOCKFILE_BYTES, |p| {
                SyncError::lockfile(Some(p), "sync lockfile exceeds 1 MiB size limit")
            })?;
            let text = String::from_utf8(verified.bytes).map_err(|_| {
                SyncError::lockfile(Some(abs_path.clone()), "sync lockfile is not valid UTF-8")
            })?;
            let parsed = SyncLockfile::from_json_str(Some(&abs_path), &text)?;
            Ok((parsed, true))
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn file_id(meta: &fs::Metadata) -> FileId {
    FileId {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

struct TrackedDir {
    path: PathBuf,
    expected_canonical: PathBuf,
    #[cfg(unix)]
    id: FileId,
}

enum TargetFileState {
    Missing(PathBuf),
    ExistingFile(PathBuf),
}

fn inspect_rel_path(
    repo_root: &Path,
    canonical_root: &Path,
    rel: &str,
    tracked_dirs: &mut BTreeMap<String, TrackedDir>,
) -> Result<TargetFileState, SyncError> {
    let segments: Vec<&str> = rel.split('/').collect();
    let (&file_name, parent_segments) = segments
        .split_last()
        .expect("validated relative path has at least one segment");

    let mut cur = repo_root.to_path_buf();
    let mut expected_canon = canonical_root.to_path_buf();
    let mut rel_prefix = String::new();
    let mut parent_missing = false;

    for &seg in parent_segments {
        if !rel_prefix.is_empty() {
            rel_prefix.push('/');
        }
        rel_prefix.push_str(seg);
        cur.push(seg);
        expected_canon.push(seg);
        if parent_missing {
            continue;
        }
        if let Some(tracked) = preflight_dir(&cur, &expected_canon)? {
            tracked_dirs.entry(rel_prefix.clone()).or_insert(tracked);
        } else {
            parent_missing = true;
        }
    }

    cur.push(file_name);
    expected_canon.push(file_name);
    if parent_missing {
        return Ok(TargetFileState::Missing(cur));
    }

    match fs::symlink_metadata(&cur) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SyncError::SymlinkRefused { path: cur });
            }
            if !meta.file_type().is_file() {
                return Err(SyncError::OverwriteRefused { path: cur });
            }
            let canon = fs::canonicalize(&cur)
                .map_err(|_| SyncError::SymlinkRefused { path: cur.clone() })?;
            if canon != expected_canon {
                return Err(SyncError::SymlinkRefused { path: cur });
            }
            Ok(TargetFileState::ExistingFile(cur))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(TargetFileState::Missing(cur)),
        Err(source) => Err(SyncError::Io { path: cur, source }),
    }
}

fn preflight_dir(path: &Path, expected_canonical: &Path) -> Result<Option<TrackedDir>, SyncError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SyncError::SymlinkRefused {
                    path: path.to_path_buf(),
                });
            }
            if !meta.file_type().is_dir() {
                return Err(SyncError::OverwriteRefused {
                    path: path.to_path_buf(),
                });
            }
            let canonical = fs::canonicalize(path).map_err(|_| SyncError::SymlinkRefused {
                path: path.to_path_buf(),
            })?;
            if canonical != expected_canonical {
                return Err(SyncError::SymlinkRefused {
                    path: path.to_path_buf(),
                });
            }
            Ok(Some(TrackedDir {
                path: path.to_path_buf(),
                expected_canonical: expected_canonical.to_path_buf(),
                #[cfg(unix)]
                id: file_id(&meta),
            }))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(SyncError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn verify_tracked_dir(dir: &TrackedDir) -> Result<(), SyncError> {
    let meta = fs::symlink_metadata(&dir.path).map_err(|_| SyncError::SymlinkRefused {
        path: dir.path.clone(),
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(SyncError::SymlinkRefused {
            path: dir.path.clone(),
        });
    }
    #[cfg(unix)]
    if file_id(&meta) != dir.id {
        return Err(SyncError::SymlinkRefused {
            path: dir.path.clone(),
        });
    }
    let canonical = fs::canonicalize(&dir.path).map_err(|_| SyncError::SymlinkRefused {
        path: dir.path.clone(),
    })?;
    if canonical != dir.expected_canonical {
        return Err(SyncError::SymlinkRefused {
            path: dir.path.clone(),
        });
    }
    Ok(())
}

fn parent_prefixes(rel: &str) -> Vec<String> {
    let mut parts: Vec<&str> = rel.split('/').collect();
    parts.pop();
    let mut out = Vec::with_capacity(parts.len());
    let mut acc = String::new();
    for seg in parts {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        out.push(acc.clone());
    }
    out
}

fn ensure_parent_dirs(
    repo_root: &Path,
    canonical_root: &Path,
    rel: &str,
    tracked_dirs: &mut BTreeMap<String, TrackedDir>,
    dir_guard: &mut CreatedDirsGuard,
) -> Result<(), SyncError> {
    for prefix in parent_prefixes(rel) {
        if let Some(existing) = tracked_dirs.get(&prefix) {
            verify_tracked_dir(existing)?;
            continue;
        }
        let mut dir_path = repo_root.to_path_buf();
        let mut expected_canonical = canonical_root.to_path_buf();
        for seg in prefix.split('/') {
            dir_path.push(seg);
            expected_canonical.push(seg);
        }
        let created = match fs::create_dir(&dir_path) {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => false,
            Err(source) => {
                return Err(SyncError::Io {
                    path: dir_path,
                    source,
                });
            }
        };
        let tracked = preflight_dir(&dir_path, &expected_canonical)?.ok_or_else(|| {
            SyncError::SymlinkRefused {
                path: dir_path.clone(),
            }
        })?;
        if created {
            dir_guard.push(dir_path);
        }
        tracked_dirs.insert(prefix, tracked);
    }
    Ok(())
}

fn verify_parent_dirs(
    rel: &str,
    tracked_dirs: &BTreeMap<String, TrackedDir>,
) -> Result<(), SyncError> {
    for prefix in parent_prefixes(rel) {
        if let Some(dir) = tracked_dirs.get(&prefix) {
            verify_tracked_dir(dir)?;
        }
    }
    Ok(())
}

fn ensure_target_not_symlink(path: &Path) -> Result<(), SyncError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SyncError::SymlinkRefused {
            path: path.to_path_buf(),
        }),
        Ok(meta) if !meta.file_type().is_file() => Err(SyncError::OverwriteRefused {
            path: path.to_path_buf(),
        }),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(SyncError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

struct VerifiedFile {
    bytes: Vec<u8>,
    #[cfg(unix)]
    mode: u32,
}

fn read_target_file(path: &Path) -> Result<VerifiedFile, SyncError> {
    read_verified_bounded(path, MAX_TARGET_BYTES, |p| SyncError::Io {
        path: p,
        source: std::io::Error::new(
            ErrorKind::InvalidData,
            "target file exceeds 10 MiB size limit",
        ),
    })
}

fn read_verified_bounded(
    path: &Path,
    max_bytes: u64,
    too_large: impl FnOnce(PathBuf) -> SyncError,
) -> Result<VerifiedFile, SyncError> {
    let pre_meta = fs::symlink_metadata(path).map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if pre_meta.file_type().is_symlink() {
        return Err(SyncError::SymlinkRefused {
            path: path.to_path_buf(),
        });
    }
    if !pre_meta.file_type().is_file() {
        return Err(SyncError::OverwriteRefused {
            path: path.to_path_buf(),
        });
    }
    if pre_meta.len() > max_bytes {
        return Err(too_large(path.to_path_buf()));
    }
    let file = File::open(path).map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let opened_meta = file.metadata().map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !opened_meta.file_type().is_file() {
        return Err(SyncError::SymlinkRefused {
            path: path.to_path_buf(),
        });
    }
    #[cfg(unix)]
    if file_id(&opened_meta) != file_id(&pre_meta) {
        return Err(SyncError::SymlinkRefused {
            path: path.to_path_buf(),
        });
    }
    if opened_meta.len() > max_bytes {
        return Err(too_large(path.to_path_buf()));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| SyncError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if (bytes.len() as u64) > max_bytes {
        return Err(too_large(path.to_path_buf()));
    }
    Ok(VerifiedFile {
        bytes,
        #[cfg(unix)]
        mode: opened_meta.mode() & 0o777,
    })
}

fn stage_temp_file(path: &Path, contents: &[u8]) -> Result<NamedTempFile, SyncError> {
    let parent = path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let mut tmp = NamedTempFile::new_in(&parent).map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    tmp.write_all(contents).map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(GENERATED_FILE_MODE))
        .map_err(|source| SyncError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    tmp.as_file().sync_all().map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(tmp)
}

fn create_backup_file(
    repo_root: &Path,
    target_abs: &Path,
    target_rel: &str,
    src: &VerifiedFile,
    unix_ts: i64,
) -> Result<String, SyncError> {
    let base_rel = format!("{target_rel}.bak.{unix_ts}");
    let parent = target_abs
        .parent()
        .map_or_else(|| repo_root.to_path_buf(), Path::to_path_buf);
    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(src.mode);
    let mut attempt: u64 = 0;
    loop {
        let rel = if attempt == 0 {
            base_rel.clone()
        } else {
            format!("{base_rel}.{attempt}")
        };
        let file_name = rel.rsplit('/').next().expect("non-empty backup filename");
        let candidate = parent.join(file_name);
        match open_opts.open(&candidate) {
            Ok(mut file) => {
                let write_res = (|| -> std::io::Result<()> {
                    file.write_all(&src.bytes)?;
                    file.sync_all()?;
                    Ok(())
                })();
                if let Err(source) = write_res {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(SyncError::Io {
                        path: candidate,
                        source,
                    });
                }
                sync_parent_dir(&parent);
                return Ok(rel);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                attempt = attempt
                    .checked_add(1)
                    .expect("backup collision counter cannot overflow u64");
            }
            Err(source) => {
                return Err(SyncError::Io {
                    path: candidate,
                    source,
                });
            }
        }
    }
}

struct CreatedDirsGuard {
    dirs: Vec<PathBuf>,
    committed: bool,
}

impl CreatedDirsGuard {
    const fn new() -> Self {
        Self {
            dirs: Vec::new(),
            committed: false,
        }
    }

    fn push(&mut self, dir: PathBuf) {
        self.dirs.push(dir);
    }

    const fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for CreatedDirsGuard {
    fn drop(&mut self) {
        if !self.committed {
            for dir in self.dirs.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

#[cfg(unix)]
fn sync_parent_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_dir: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_digest_matches_known_vector() {
        // Empty input SHA-256.
        assert_eq!(
            sha256_digest(b""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(is_valid_sha256_digest(&sha256_digest(b"hello")));
        assert!(!is_valid_sha256_digest(
            "sha256:E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855"
        ));
        assert!(!is_valid_sha256_digest("md5:deadbeef"));
        assert!(!is_valid_sha256_digest("sha256:abcd"));
    }

    #[test]
    fn lockfile_serialization_is_deterministic_with_two_space_indent_and_trailing_lf() {
        let mut lf = SyncLockfile::new();
        lf.files
            .insert(".greptile/config.json".to_owned(), sha256_digest(b"{}\n"));
        lf.files
            .insert(".coderabbit.yaml".to_owned(), sha256_digest(b"a: 1\n"));
        let json = lf.to_json_string().unwrap();
        assert!(json.ends_with('\n'));
        assert!(!json.ends_with("\n\n"));
        assert!(!json.contains('\r'));
        let expected = format!(
            "{{\n  \"schema_version\": 1,\n  \"files\": {{\n    \".coderabbit.yaml\": \"{}\",\n    \".greptile/config.json\": \"{}\"\n  }}\n}}\n",
            sha256_digest(b"a: 1\n"),
            sha256_digest(b"{}\n"),
        );
        assert_eq!(json, expected);
        assert_eq!(SyncLockfile::from_json_str(None, &json).unwrap(), lf);
    }

    #[test]
    fn lockfile_rejects_invalid_paths_digests_and_unknown_fields_without_leaking() {
        use std::error::Error as _;

        let sentinel = "SECRET_LOCKFILE_TOKEN_XYZ";
        let valid_digest = sha256_digest(b"ok");
        let cases = [
            String::from(r#"{"schema_version": 2, "files": {}}"#),
            format!(r#"{{"schema_version": 1, "files": {{}}, "{sentinel}": 1}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"../escape": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"a/../b": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"./a": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"/etc/passwd": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"C:\\evil": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"C:/evil": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"a\\b": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"a//b": "{valid_digest}"}}}}"#),
            format!(
                r#"{{"schema_version": 1, "files": {{".secondchair/sync.lock": "{valid_digest}"}}}}"#
            ),
            format!(
                r#"{{"schema_version": 1, "files": {{".SECONDCHAIR/sync.lock": "{valid_digest}"}}}}"#
            ),
            format!(r#"{{"schema_version": 1, "files": {{".git/HEAD": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{".GIT/config": "{valid_digest}"}}}}"#),
            format!(
                r#"{{"schema_version": 1, "files": {{".secondchair.toml": "{valid_digest}"}}}}"#
            ),
            format!(r#"{{"schema_version": 1, "files": {{"CLAUDE.md": "{valid_digest}"}}}}"#),
            format!(r#"{{"schema_version": 1, "files": {{"README.md:ads": "{valid_digest}"}}}}"#),
            format!(
                r#"{{"schema_version": 1, "files": {{".coderabbit.yaml": "sha256:{sentinel}"}}}}"#
            ),
            format!(
                r#"{{"schema_version": 1, "files": {{".coderabbit.yaml": "{}", ".coderabbit.yaml": "{valid_digest}"}}}}"#,
                valid_digest.to_uppercase()
            ),
            String::from("[1, {}]"),
            format!(r#"{{"schema_version": 1, "files": {{".coderabbit.yaml": "{sentinel}"#),
        ];
        for raw in cases {
            let err = SyncLockfile::from_json_str(None, &raw).unwrap_err();
            assert_eq!(err.exit_code(), 1, "raw={raw}");
            assert!(
                matches!(err, SyncError::Lockfile { .. }),
                "raw={raw}, err={err:?}"
            );
            assert!(err.source().is_none());
            assert!(
                !format!("{err} | {err:?}").contains(sentinel),
                "leaked sentinel for raw={raw}: {err:?}"
            );
        }
        assert!(serde_json::from_str::<SyncLockfile>("[1, {}]").is_err());
        assert!(
            validate_relative_target_path(".git/HEAD").is_err()
                && validate_relative_target_path(".SECONDCHAIR/x").is_err()
                && validate_relative_target_path(".SecondChair.toml").is_err()
                && validate_relative_target_path("REVIEW.md:stream").is_err()
        );
    }
}
