//! Legacy remote workspace runtime migration (`~/.openbitfun/remote_ssh/...` ->
//! `~/.openbitfun/projects/<24-hex>/`).
//!
//! Migrates legacy runtime subdirectories one by one so nested remote
//! workspaces remain isolated. When `sessions/` already exists at the
//! destination, merges entries per session without overwriting or deleting user
//! data, preserving both copies on same-ID conflict and allowing safe re-runs
//! after mid-way interruption.

use log::{error, info, warn};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub(super) const LEGACY_REMOTE_RUNTIME_DIRECTORIES: &[&str] = &[
    "sessions",
    "request-traces",
    "snapshots",
    "locks",
    "config",
    "plans",
];

const LEGACY_MIGRATION_STAGING_DIR: &str = ".legacy-migration-staging";
const RUNTIME_LAYOUT_STATE_FILE: &str = "runtime_layout_state.json";

/// Rebuildable derived files stored directly under `sessions/`.
/// Invalidated at destination after merging so `SessionMetadataStore` and
/// `SessionSearchSqliteIndex` rebuild from authoritative per-session files.
const REBUILDABLE_SESSION_ROOT_FILES: &[&str] = &[
    "index.json",
    "product-search-v1.sqlite",
    "product-search-v1.sqlite-wal",
    "product-search-v1.sqlite-shm",
];

/// Lock file created by `SessionMetadataStore` at the root of `sessions/`.
/// Removable from an emptied legacy `sessions/` directory, never deleted from
/// the destination directory.
const SESSION_ROOT_LOCK_FILE: &str = ".index.lock";

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MigrationFaultPoint {
    BeforeSessionEntry(String),
    AfterConflictStaging(String),
    AfterConflictCommit(String),
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct MigrationFaultHook {
    point: Option<MigrationFaultPoint>,
}

#[cfg(test)]
impl MigrationFaultHook {
    pub(super) fn trigger_once(point: MigrationFaultPoint) -> Self {
        Self { point: Some(point) }
    }

    fn check(&mut self, current: MigrationFaultPoint) -> io::Result<()> {
        if self.point.as_ref() == Some(&current) {
            self.point = None;
            return Err(io::Error::other(format!(
                "injected migration interruption at {current:?}"
            )));
        }
        Ok(())
    }
}

#[cfg(not(test))]
#[derive(Default)]
pub(super) struct MigrationFaultHook;

enum NonSessionsPlan {
    Rename {
        source: PathBuf,
        destination: PathBuf,
    },
    ReplaceEmptyDestination {
        source: PathBuf,
        destination: PathBuf,
    },
    RemoveLegacyAfterSuccess {
        source: PathBuf,
    },
}

enum MovedNonSessions {
    Renamed {
        source: PathBuf,
        destination: PathBuf,
    },
}

pub(super) fn migrate_legacy_remote_runtime_dir(
    legacy_root: &Path,
    runtime_root: &Path,
    #[cfg_attr(not(test), allow(unused_variables))] fault_hook: &mut MigrationFaultHook,
) -> PathBuf {
    if legacy_root == runtime_root || !legacy_root.is_dir() {
        return runtime_root.to_path_buf();
    }
    if is_symlink_or_reparse(legacy_root) || is_symlink_or_reparse(runtime_root) {
        warn!(
            "Cannot migrate legacy remote workspace runtime across a linked directory: source={}, destination={}",
            legacy_root.display(),
            runtime_root.display()
        );
        return legacy_root.to_path_buf();
    }

    let directories: Vec<(&str, PathBuf, PathBuf)> = LEGACY_REMOTE_RUNTIME_DIRECTORIES
        .iter()
        .map(|&name| (name, legacy_root.join(name), runtime_root.join(name)))
        .filter(|(_, source, _)| source.is_dir())
        .collect();
    if directories.is_empty() {
        return runtime_root.to_path_buf();
    }

    let mut non_sessions_plans = Vec::new();
    let mut deferred_legacy_removals = Vec::new();
    let mut sessions_pair: Option<(PathBuf, PathBuf)> = None;

    for (name, source, destination) in directories {
        if is_symlink_or_reparse(&source) || is_symlink_or_reparse(&destination) {
            warn!(
                "Cannot migrate legacy remote workspace runtime across a linked path: source={}, destination={}",
                source.display(),
                destination.display()
            );
            return legacy_root.to_path_buf();
        }

        if name == "sessions" {
            if destination.exists() && !destination.is_dir() {
                warn!(
                    "Cannot migrate legacy remote workspace runtime into an existing directory: source={}, destination={}",
                    source.display(),
                    destination.display()
                );
                return legacy_root.to_path_buf();
            }
            sessions_pair = Some((source, destination));
            continue;
        }

        if !destination.exists() {
            non_sessions_plans.push(NonSessionsPlan::Rename {
                source,
                destination,
            });
            continue;
        }

        if name == "config"
            && destination.is_dir()
            && (is_only_runtime_layout_state_dir(&source).unwrap_or(false)
                || is_empty_dir_tree(&source).unwrap_or(false))
        {
            non_sessions_plans.push(NonSessionsPlan::RemoveLegacyAfterSuccess { source });
            continue;
        }

        if destination.is_dir() && is_empty_dir_tree(&destination).unwrap_or(false) {
            if is_empty_dir_tree(&source).unwrap_or(false) {
                non_sessions_plans.push(NonSessionsPlan::RemoveLegacyAfterSuccess { source });
            } else {
                non_sessions_plans.push(NonSessionsPlan::ReplaceEmptyDestination {
                    source,
                    destination,
                });
            }
            continue;
        }

        warn!(
            "Cannot migrate legacy remote workspace runtime into an existing directory: source={}, destination={}",
            source.display(),
            destination.display()
        );
        return legacy_root.to_path_buf();
    }

    if let Err(error) = fs::create_dir_all(runtime_root) {
        warn!(
            "Failed to prepare new remote workspace runtime: runtime_root={}, error={}",
            runtime_root.display(),
            error
        );
        return legacy_root.to_path_buf();
    }

    // When `sessions/` already exists at the destination, merge it before moving
    // other directories so a mid-merge interruption never splits `snapshots/`
    // or other sibling directories away from `legacy_root`.
    let rename_sessions_after_non_sessions = match sessions_pair {
        Some((source_sessions, dest_sessions)) if dest_sessions.exists() => {
            if let Err(error) = merge_legacy_sessions_dir(
                &source_sessions,
                &dest_sessions,
                runtime_root,
                fault_hook,
            ) {
                warn!(
                    "Failed to merge legacy remote workspace sessions into existing directory: source={}, destination={}, error={}",
                    source_sessions.display(),
                    dest_sessions.display(),
                    error
                );
                return legacy_root.to_path_buf();
            }
            None
        }
        other => other,
    };

    let mut moved_non_sessions = Vec::new();
    for plan in non_sessions_plans {
        match plan {
            NonSessionsPlan::Rename {
                source,
                destination,
            } => {
                if let Err(error) = fs::rename(&source, &destination) {
                    warn!(
                        "Failed to migrate legacy remote workspace runtime directory: source={}, destination={}, error={}",
                        source.display(),
                        destination.display(),
                        error
                    );
                    rollback_moved_non_sessions(&moved_non_sessions);
                    return legacy_root.to_path_buf();
                }
                moved_non_sessions.push(MovedNonSessions::Renamed {
                    source,
                    destination,
                });
            }
            NonSessionsPlan::ReplaceEmptyDestination {
                source,
                destination,
            } => {
                if let Err(error) = remove_empty_dir_tree(&destination) {
                    warn!(
                        "Failed to clear empty remote workspace runtime scaffold: destination={}, error={}",
                        destination.display(),
                        error
                    );
                    rollback_moved_non_sessions(&moved_non_sessions);
                    return legacy_root.to_path_buf();
                }
                if let Err(error) = fs::rename(&source, &destination) {
                    warn!(
                        "Failed to migrate legacy remote workspace runtime directory: source={}, destination={}, error={}",
                        source.display(),
                        destination.display(),
                        error
                    );
                    rollback_moved_non_sessions(&moved_non_sessions);
                    return legacy_root.to_path_buf();
                }
                moved_non_sessions.push(MovedNonSessions::Renamed {
                    source,
                    destination,
                });
            }
            NonSessionsPlan::RemoveLegacyAfterSuccess { source } => {
                deferred_legacy_removals.push(source);
            }
        }
    }

    if let Some((source_sessions, dest_sessions)) = rename_sessions_after_non_sessions {
        if let Err(error) = fs::rename(&source_sessions, &dest_sessions) {
            warn!(
                "Failed to migrate legacy remote workspace runtime directory: source={}, destination={}, error={}",
                source_sessions.display(),
                dest_sessions.display(),
                error
            );
            rollback_moved_non_sessions(&moved_non_sessions);
            return legacy_root.to_path_buf();
        }
    }

    for legacy_dir in deferred_legacy_removals {
        if legacy_dir.file_name() == Some(OsStr::new("config"))
            && is_only_runtime_layout_state_dir(&legacy_dir).unwrap_or(false)
        {
            let _ = fs::remove_file(legacy_dir.join(RUNTIME_LAYOUT_STATE_FILE));
            let _ = fs::remove_dir(&legacy_dir);
        } else {
            let _ = remove_empty_dir_tree(&legacy_dir);
        }
    }

    // Keep nested legacy workspace runtimes in place.
    if let Ok(mut entries) = fs::read_dir(legacy_root) {
        if entries.next().is_none() {
            let _ = fs::remove_dir(legacy_root);
        }
    }

    runtime_root.to_path_buf()
}

fn rollback_moved_non_sessions(moved: &[MovedNonSessions]) {
    for entry in moved.iter().rev() {
        let MovedNonSessions::Renamed {
            source,
            destination,
        } = entry;
        if let Err(error) = fs::rename(destination, source) {
            error!(
                "Failed to roll back remote runtime migration: source={}, destination={}, error={}",
                destination.display(),
                source.display(),
                error
            );
        }
    }
}

fn merge_legacy_sessions_dir(
    source_sessions: &Path,
    dest_sessions: &Path,
    runtime_root: &Path,
    #[cfg_attr(not(test), allow(unused_variables))] fault_hook: &mut MigrationFaultHook,
) -> io::Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(source_sessions)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    let mut derived_source_files = Vec::new();
    let mut work_entries = Vec::new();

    for entry in entries {
        if is_symlink_or_reparse(&entry) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "refusing to migrate linked session entry: {}",
                    entry.display()
                ),
            ));
        }
        let metadata = fs::symlink_metadata(&entry)?;
        let file_name = entry
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 session entry"))?;
        if metadata.is_file() && is_derived_source_session_root_file(file_name) {
            derived_source_files.push(entry);
        } else if metadata.is_dir() || metadata.is_file() {
            work_entries.push((entry, metadata.is_dir()));
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported special entry in sessions: {}", entry.display()),
            ));
        }
    }

    let staging_root = runtime_root.join(LEGACY_MIGRATION_STAGING_DIR);
    if is_symlink_or_reparse(&staging_root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "linked migration staging directory: {}",
                staging_root.display()
            ),
        ));
    }
    let mut merged_any = false;
    let mut merge_result: io::Result<()> = Ok(());

    for (src_path, is_dir) in work_entries {
        let name = src_path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 session entry"))?
            .to_string();

        #[cfg(test)]
        if let Err(error) = fault_hook.check(MigrationFaultPoint::BeforeSessionEntry(name.clone()))
        {
            merge_result = Err(error);
            break;
        }

        let dest_path = dest_sessions.join(&name);
        let step_result = match entry_exists(&dest_path) {
            Err(error) => Err(error),
            Ok(false) => fs::rename(&src_path, &dest_path).map(|()| true),
            Ok(true) if is_dir => merge_conflicting_session_dir(
                &src_path,
                &name,
                source_sessions,
                dest_sessions,
                &staging_root,
                fault_hook,
            ),
            Ok(true) => merge_conflicting_root_file(
                &src_path,
                &dest_path,
                &name,
                source_sessions,
                dest_sessions,
            ),
        };

        match step_result {
            Ok(changed) => {
                merged_any |= changed;
            }
            Err(error) => {
                merge_result = Err(error);
                break;
            }
        }
    }

    if merged_any {
        invalidate_destination_derived_caches(dest_sessions);
    }

    merge_result?;

    for derived in derived_source_files {
        match fs::remove_file(&derived) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    // Only remove an empty staging directory. Other temporary entries may
    // still belong to another process or an interrupted migration.
    let _ = fs::remove_dir(&staging_root);

    fs::remove_dir(source_sessions)?;
    info!(
        "Merged legacy remote workspace sessions into existing runtime directory: source={}, destination={}",
        source_sessions.display(),
        dest_sessions.display()
    );
    Ok(())
}

// Rename replaces a dangling link even though Path::exists follows it and
// reports false. Only a missing directory entry is safe to use.
fn entry_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn merge_conflicting_session_dir(
    src_dir: &Path,
    old_id: &str,
    source_sessions: &Path,
    dest_sessions: &Path,
    staging_root: &Path,
    #[cfg_attr(not(test), allow(unused_variables))] fault_hook: &mut MigrationFaultHook,
) -> io::Result<bool> {
    let hash8 = tree_fingerprint_hex8(src_dir)?;
    let mut chosen_id: Option<String> = None;

    for attempt in 1u32..=10_000 {
        let candidate = if attempt == 1 {
            format!("{old_id}-legacy-{hash8}")
        } else {
            format!("{old_id}-legacy-{hash8}-{attempt}")
        };
        if openbitfun_core_types::validate_session_id(&candidate).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot construct valid conflict session id from '{old_id}'"),
            ));
        }

        let candidate_dest = dest_sessions.join(&candidate);
        if entry_exists(&candidate_dest)? {
            if !is_symlink_or_reparse(&candidate_dest)
                && candidate_dest.is_dir()
                && verify_migrated_session_matches(src_dir, &candidate_dest, old_id, &candidate)?
            {
                // Previous run committed `candidate_dest` atomically before crashing
                // prior to removing `src_dir`. Finish cleanup without duplicating.
                fs::remove_dir_all(src_dir)?;
                return Ok(true);
            }
            continue;
        }
        if entry_exists(&source_sessions.join(&candidate))? {
            continue;
        }
        chosen_id = Some(candidate);
        break;
    }

    let new_id = chosen_id.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("exhausted preserved session ids for conflicting session '{old_id}'"),
        )
    })?;

    fs::create_dir_all(staging_root)?;
    let staging_dir = staging_root.join(format!("{new_id}.tmp"));
    if staging_dir.exists() {
        fs::remove_dir_all(&staging_dir)?;
    }
    fs::create_dir(&staging_dir)?;

    copy_and_rewrite_session_tree(src_dir, &staging_dir, old_id, &new_id)?;

    #[cfg(test)]
    fault_hook.check(MigrationFaultPoint::AfterConflictStaging(
        old_id.to_string(),
    ))?;

    let final_dest = dest_sessions.join(&new_id);
    fs::rename(&staging_dir, &final_dest)?;

    #[cfg(test)]
    fault_hook.check(MigrationFaultPoint::AfterConflictCommit(old_id.to_string()))?;

    fs::remove_dir_all(src_dir)?;
    warn!(
        "Preserved conflicting legacy remote session under a distinct ID: original_id={}, preserved_id={}, destination={}",
        old_id,
        new_id,
        final_dest.display()
    );
    Ok(true)
}

fn merge_conflicting_root_file(
    src_file: &Path,
    dest_file: &Path,
    file_name: &str,
    source_sessions: &Path,
    dest_sessions: &Path,
) -> io::Result<bool> {
    let src_bytes = fs::read(src_file)?;
    if !is_symlink_or_reparse(dest_file) && dest_file.is_file() && fs::read(dest_file)? == src_bytes
    {
        fs::remove_file(src_file)?;
        return Ok(false);
    }

    let hash8 = bytes_fingerprint_hex8(&src_bytes);
    let (stem, ext) = split_file_name(file_name);
    let mut chosen_name: Option<String> = None;

    for attempt in 1u32..=10_000 {
        let suffix = if attempt == 1 {
            format!("-legacy-{hash8}")
        } else {
            format!("-legacy-{hash8}-{attempt}")
        };
        let candidate = match ext {
            Some(ext) => format!("{stem}{suffix}.{ext}"),
            None => format!("{stem}{suffix}"),
        };
        let candidate_dest = dest_sessions.join(&candidate);
        if entry_exists(&candidate_dest)? {
            if !is_symlink_or_reparse(&candidate_dest)
                && candidate_dest.is_file()
                && fs::read(&candidate_dest)? == src_bytes
            {
                fs::remove_file(src_file)?;
                return Ok(true);
            }
            continue;
        }
        if entry_exists(&source_sessions.join(&candidate))? {
            continue;
        }
        chosen_name = Some(candidate);
        break;
    }

    let preserved_name = chosen_name.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("exhausted preserved filenames for conflicting file '{file_name}'"),
        )
    })?;

    // Like non-conflicting files, these require no content rewrite.
    fs::rename(src_file, dest_sessions.join(&preserved_name))?;
    Ok(true)
}

fn invalidate_destination_derived_caches(dest_sessions: &Path) {
    for name in REBUILDABLE_SESSION_ROOT_FILES {
        let path = dest_sessions.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                warn!(
                    "Failed to invalidate derived session cache after legacy merge: path={}, error={}",
                    path.display(),
                    error
                );
            }
        }
    }
}

fn is_derived_source_session_root_file(name: &str) -> bool {
    REBUILDABLE_SESSION_ROOT_FILES.contains(&name) || name == SESSION_ROOT_LOCK_FILE
}

fn split_file_name(name: &str) -> (&str, Option<&str>) {
    let path = Path::new(name);
    match (
        path.file_stem().and_then(OsStr::to_str),
        path.extension().and_then(OsStr::to_str),
    ) {
        (Some(stem), Some(ext)) if !stem.is_empty() && !ext.is_empty() => (stem, Some(ext)),
        _ => (name, None),
    }
}

fn collect_relative_tree(root: &Path) -> io::Result<(BTreeSet<String>, BTreeSet<String>)> {
    fn visit(
        root: &Path,
        dir: &Path,
        dirs: &mut BTreeSet<String>,
        files: &mut BTreeSet<String>,
    ) -> io::Result<()> {
        let mut children: Vec<PathBuf> = fs::read_dir(dir)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<io::Result<Vec<_>>>()?;
        children.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

        for child in children {
            if is_symlink_or_reparse(&child) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("linked path inside session directory: {}", child.display()),
                ));
            }
            let rel = relative_posix_path(root, &child)?;
            let meta = fs::symlink_metadata(&child)?;
            if meta.is_dir() {
                dirs.insert(rel);
                visit(root, &child, dirs, files)?;
            } else if meta.is_file() {
                files.insert(rel);
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("special file inside session directory: {}", child.display()),
                ));
            }
        }
        Ok(())
    }

    let mut dirs = BTreeSet::new();
    let mut files = BTreeSet::new();
    visit(root, root, &mut dirs, &mut files)?;
    Ok((dirs, files))
}

fn relative_posix_path(root: &Path, path: &Path) -> io::Result<String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let text = rel
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 relative path"))?;
    // These are host-local artifact names. On Unix a backslash is a literal
    // filename byte, so replacing it could collapse two files into one.
    Ok(text.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn tree_fingerprint_hex8(root: &Path) -> io::Result<String> {
    let (dirs, files) = collect_relative_tree(root)?;
    let mut hasher = Sha256::new();
    for dir in &dirs {
        hasher.update(b"D\0");
        hasher.update(dir.as_bytes());
        hasher.update(b"\0");
    }
    for file in &files {
        let bytes = fs::read(root.join(file))?;
        hasher.update(b"F\0");
        hasher.update(file.as_bytes());
        hasher.update(b"\0");
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    Ok(hex::encode(&digest[..4]))
}

fn bytes_fingerprint_hex8(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(&digest[..4])
}

fn copy_and_rewrite_session_tree(
    src_root: &Path,
    dst_root: &Path,
    old_id: &str,
    new_id: &str,
) -> io::Result<()> {
    let (dirs, files) = collect_relative_tree(src_root)?;
    for rel_dir in dirs {
        fs::create_dir_all(dst_root.join(&rel_dir))?;
    }
    for rel_file in files {
        let src_bytes = fs::read(src_root.join(&rel_file))?;
        let out_bytes = rewrite_session_file_bytes(&rel_file, &src_bytes, old_id, new_id);
        let dst_file = dst_root.join(&rel_file);
        if let Some(parent) = dst_file.parent() {
            fs::create_dir_all(parent)?;
        }
        write_file_durable(&dst_file, &out_bytes)?;
    }
    Ok(())
}

fn verify_migrated_session_matches(
    src_root: &Path,
    dst_root: &Path,
    old_id: &str,
    new_id: &str,
) -> io::Result<bool> {
    let (src_dirs, src_files) = collect_relative_tree(src_root)?;
    let (dst_dirs, dst_files) = match collect_relative_tree(dst_root) {
        Ok(tree) => tree,
        Err(_) => return Ok(false),
    };
    if src_dirs != dst_dirs || src_files != dst_files {
        return Ok(false);
    }
    for rel_file in src_files {
        let src_bytes = fs::read(src_root.join(&rel_file))?;
        let expected = rewrite_session_file_bytes(&rel_file, &src_bytes, old_id, new_id);
        let actual = fs::read(dst_root.join(&rel_file))?;
        if actual != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

fn write_file_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Tolerantly rewrites session ID fields inside known per-session JSON files so
/// a preserved conflicting legacy copy can be listed, opened, and resumed under
/// its distinct directory ID without losing any unknown fields or raw files.
fn rewrite_session_file_bytes(
    rel_posix_path: &str,
    bytes: &[u8],
    old_id: &str,
    new_id: &str,
) -> Vec<u8> {
    let rewrite_evidence_events = rel_posix_path == "evidence-ledger.json";
    let should_rewrite_top_level_id = matches!(
        rel_posix_path,
        "metadata.json"
            | "turn-catalog.json"
            | "token-anchors.json"
            | "usage-context.json"
            | "evidence-ledger.json"
    ) || (rel_posix_path.starts_with("turns/")
        && rel_posix_path.ends_with(".json"))
        || (rel_posix_path.starts_with("snapshots/skill-agent-")
            && rel_posix_path.ends_with(".json"));

    if !should_rewrite_top_level_id {
        return bytes.to_vec();
    }

    let trimmed = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    let mut value: Value = match serde_json::from_slice(trimmed) {
        Ok(value) => value,
        Err(error) => {
            warn!(
                "Preserving unparseable legacy session file verbatim during conflict merge: file={}, error={}",
                rel_posix_path, error
            );
            return bytes.to_vec();
        }
    };

    let mut changed = false;
    if let Some(obj) = value.as_object_mut() {
        changed |= replace_matching_session_id_fields(obj, old_id, new_id);
        if rewrite_evidence_events {
            if let Some(events) = obj.get_mut("events").and_then(Value::as_array_mut) {
                for event in events {
                    if let Some(event_obj) = event.as_object_mut() {
                        changed |= replace_matching_session_id_fields(event_obj, old_id, new_id);
                    }
                }
            }
        }
    }

    if !changed {
        return bytes.to_vec();
    }

    serde_json::to_vec_pretty(&value).unwrap_or_else(|_| bytes.to_vec())
}

fn replace_matching_session_id_fields(
    obj: &mut serde_json::Map<String, Value>,
    old_id: &str,
    new_id: &str,
) -> bool {
    let mut changed = false;
    for key in ["sessionId", "session_id"] {
        if obj
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| value == old_id)
        {
            obj.insert(key.to_string(), Value::String(new_id.to_string()));
            changed = true;
        }
    }
    changed
}

fn is_only_runtime_layout_state_dir(dir: &Path) -> io::Result<bool> {
    if is_symlink_or_reparse(dir) || !dir.is_dir() {
        return Ok(false);
    }
    let mut found_layout = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if is_symlink_or_reparse(&path) {
            return Ok(false);
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_file() && entry.file_name() == OsStr::new(RUNTIME_LAYOUT_STATE_FILE) {
            found_layout = true;
        } else {
            return Ok(false);
        }
    }
    Ok(found_layout)
}

fn is_empty_dir_tree(dir: &Path) -> io::Result<bool> {
    if is_symlink_or_reparse(dir) || !dir.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if is_symlink_or_reparse(&path) {
            return Ok(false);
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            if !is_empty_dir_tree(&path)? {
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

fn remove_empty_dir_tree(dir: &Path) -> io::Result<()> {
    if !is_empty_dir_tree(dir)? {
        return Err(io::Error::new(
            io::ErrorKind::DirectoryNotEmpty,
            format!("refusing to remove non-empty directory: {}", dir.display()),
        ));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            remove_empty_dir_tree(&path)?;
        }
    }
    fs::remove_dir(dir)
}

fn is_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        return meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{
        migrate_legacy_remote_runtime_dir, tree_fingerprint_hex8, MigrationFaultHook,
        MigrationFaultPoint, LEGACY_MIGRATION_STAGING_DIR,
    };
    use crate::infrastructure::app_paths::PathManager;
    use openbitfun_services_core::workspace_identity::{
        remote_workspace_runtime_key, remote_workspace_runtime_root,
    };
    use serde_json::{json, Value};
    use std::fs;
    use std::path::{Path, PathBuf};

    struct RemoteMigrationFixture {
        _temp: tempfile::TempDir,
        pm: PathManager,
        host: &'static str,
        remote_root: &'static str,
        legacy: PathBuf,
        runtime: PathBuf,
    }

    impl RemoteMigrationFixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir should be created");
            let pm = PathManager::with_user_root_for_tests(temp.path().join("user"));
            let host = "dev.example.com";
            let remote_root = "/root/repos";
            let legacy =
                remote_workspace_runtime_root(pm.remote_ssh_mirror_root_dir(), host, remote_root);
            let runtime = pm
                .projects_root()
                .join(remote_workspace_runtime_key(host, remote_root));
            Self {
                _temp: temp,
                pm,
                host,
                remote_root,
                legacy,
                runtime,
            }
        }
    }

    fn write_json(path: &Path, value: &Value) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent dir should exist");
        }
        fs::write(
            path,
            serde_json::to_vec_pretty(value).expect("json should serialize"),
        )
        .expect("json file should be written");
    }

    fn read_json(path: &Path) -> Value {
        let raw = fs::read(path).expect("json file should be readable");
        serde_json::from_slice(&raw).expect("json file should parse")
    }

    fn write_rich_session(sessions_root: &Path, session_id: &str, name: &str, marker: &str) {
        let dir = sessions_root.join(session_id);
        fs::create_dir_all(dir.join("turns")).unwrap();
        fs::create_dir_all(dir.join("snapshots")).unwrap();
        fs::create_dir_all(dir.join("artifacts")).unwrap();
        fs::create_dir_all(dir.join("tool-results")).unwrap();

        write_json(
            &dir.join("metadata.json"),
            &json!({
                "schema_version": 2,
                "sessionId": session_id,
                "sessionName": name,
                "agentType": "agentic",
                "modelName": "test-model",
                "createdAt": 1000,
                "lastActiveAt": 2000,
                "turnCount": 1,
                "messageCount": 2,
                "toolCallCount": 0,
                "status": "active",
                "tags": [],
                "unknownFutureField": { "marker": marker }
            }),
        );
        write_json(
            &dir.join("state.json"),
            &json!({
                "schema_version": 2,
                "config": { "workspace_path": "/root/repos", "remote_ssh_host": "dev.example.com" },
                "snapshot_session_id": format!("snap-{marker}"),
                "runtime_state": "Idle"
            }),
        );
        write_json(
            &dir.join("turns").join("turn-0000.json"),
            &json!({
                "schema_version": 2,
                "turnId": format!("turn-{marker}"),
                "turnIndex": 0,
                "sessionId": session_id,
                "timestamp": 1500,
                "userMessage": {
                    "id": format!("user-{marker}"),
                    "content": format!("hello {marker}"),
                    "timestamp": 1500
                },
                "modelRounds": [],
                "startTime": 1500,
                "status": "completed"
            }),
        );
        write_json(
            &dir.join("turn-catalog.json"),
            &json!({
                "schemaVersion": 1,
                "sessionId": session_id,
                "revision": format!("rev-{marker}"),
                "totalTurnCount": 1,
                "complete": true,
                "entries": []
            }),
        );
        write_json(
            &dir.join("evidence-ledger.json"),
            &json!({
                "schema_version": 1,
                "session_id": session_id,
                "events": [
                    { "event_id": "evt-1", "session_id": session_id, "turn_id": "t0" }
                ]
            }),
        );
        write_json(
            &dir.join("token-anchors.json"),
            &json!({
                "schema_version": 1,
                "session_id": session_id,
                "anchors": []
            }),
        );
        write_json(
            &dir.join("usage-context.json"),
            &json!({
                "schemaVersion": 1,
                "sessionId": session_id,
                "turnId": "t0",
                "turnIndex": 0,
                "capturedAt": 1500,
                "contents": {}
            }),
        );
        write_json(
            &dir.join("snapshots").join("skill-agent-0000.json"),
            &json!({
                "schema_version": 1,
                "session_id": session_id,
                "turn_index": 0,
                "snapshot": {}
            }),
        );
        fs::write(dir.join("artifacts").join("note.bin"), marker.as_bytes()).unwrap();
    }

    #[test]
    fn remote_runtime_migration_destination_absent_moves_all_sessions() {
        let fx = RemoteMigrationFixture::new();
        assert!(!fx.runtime.exists());

        write_rich_session(&fx.legacy.join("sessions"), "sess-a", "Session A", "a");
        write_rich_session(&fx.legacy.join("sessions"), "sess-b", "Session B", "b");

        let resolved = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);

        assert_eq!(resolved, fx.runtime);
        assert!(fx.runtime.join("sessions/sess-a/metadata.json").is_file());
        assert!(fx.runtime.join("sessions/sess-b/metadata.json").is_file());
        assert!(!fx.legacy.exists());
        assert_eq!(
            fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root),
            fx.runtime
        );
    }

    #[test]
    fn remote_runtime_migration_destination_empty_merges_sessions_and_preserves_nested_child() {
        let fx = RemoteMigrationFixture::new();
        write_rich_session(
            &fx.legacy.join("sessions"),
            "sess-old",
            "Old Session",
            "old",
        );
        write_json(
            &fx.legacy.join("sessions/index.json"),
            &json!({ "schema_version": 2, "sessions": [], "metadata_file_count": 0 }),
        );
        write_json(
            &fx.legacy.join("config/runtime_layout_state.json"),
            &json!({ "layout_version": 1, "runtime_root": fx.legacy.display().to_string() }),
        );
        fs::create_dir_all(fx.legacy.join("locks")).unwrap();

        // Nested legacy workspace under the same parent must stay untouched.
        let nested_legacy = remote_workspace_runtime_root(
            fx.pm.remote_ssh_mirror_root_dir(),
            fx.host,
            "/root/repos/child-project",
        );
        write_rich_session(
            &nested_legacy.join("sessions"),
            "sess-child",
            "Child Session",
            "child",
        );

        // Pre-create empty destination scaffold matching `ensure_remote_workspace_runtime`.
        for dir in [
            "sessions",
            "request-traces",
            "snapshots/by_hash",
            "snapshots/metadata",
            "snapshots/baselines",
            "snapshots/operations",
            "locks",
            "config",
        ] {
            fs::create_dir_all(fx.runtime.join(dir)).unwrap();
        }
        write_json(
            &fx.runtime.join("config/runtime_layout_state.json"),
            &json!({ "layout_version": 1, "runtime_root": fx.runtime.display().to_string() }),
        );

        let resolved = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);

        assert_eq!(resolved, fx.runtime);
        assert!(fx.runtime.join("sessions/sess-old/metadata.json").is_file());
        assert_eq!(
            read_json(&fx.runtime.join("sessions/sess-old/metadata.json"))["sessionId"],
            "sess-old"
        );
        assert!(!fx.legacy.join("sessions").exists());
        assert!(!fx.legacy.join("config").exists());
        assert!(!fx.legacy.join("locks").exists());
        assert!(nested_legacy
            .join("sessions/sess-child/metadata.json")
            .is_file());
        assert!(!fx.runtime.join("child-project").exists());
    }

    #[test]
    fn remote_runtime_migration_clears_empty_session_recovery_leftover_source() {
        let fx = RemoteMigrationFixture::new();
        // Simulate state left by `session_recovery::apply()`: sessions were moved to
        // `projects/<id>/sessions`, while `remote_ssh/.../sessions/index.json` remains.
        write_json(
            &fx.legacy.join("sessions/index.json"),
            &json!({ "schema_version": 2, "sessions": [], "metadata_file_count": 0 }),
        );
        write_rich_session(
            &fx.runtime.join("sessions"),
            "sess-recovered",
            "Recovered Old Session",
            "recovered",
        );
        write_json(
            &fx.runtime.join("sessions/index.json"),
            &json!({ "schema_version": 2, "sessions": [], "metadata_file_count": 1 }),
        );

        let resolved = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);

        assert_eq!(resolved, fx.runtime);
        assert!(fx
            .runtime
            .join("sessions/sess-recovered/metadata.json")
            .is_file());
        assert!(!fx.legacy.exists());
    }

    #[test]
    fn remote_runtime_migration_partial_overlap_merges_disjoint_sessions_and_invalidates_caches() {
        let fx = RemoteMigrationFixture::new();
        write_rich_session(
            &fx.legacy.join("sessions"),
            "sess-legacy-1",
            "Legacy 1",
            "l1",
        );
        write_rich_session(
            &fx.legacy.join("sessions"),
            "sess-legacy-2",
            "Legacy 2",
            "l2",
        );
        write_json(
            &fx.legacy.join("sessions/index.json"),
            &json!({ "stale": "legacy" }),
        );

        write_rich_session(&fx.runtime.join("sessions"), "sess-new-1", "New 1", "n1");
        write_json(
            &fx.runtime.join("sessions/index.json"),
            &json!({ "stale": "destination" }),
        );
        fs::write(
            fx.runtime.join("sessions/product-search-v1.sqlite"),
            b"stale sqlite cache",
        )
        .unwrap();

        let resolved = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);

        assert_eq!(resolved, fx.runtime);
        assert!(!fx.legacy.exists());
        assert_eq!(
            fs::read(fx.runtime.join("sessions/sess-new-1/artifacts/note.bin")).unwrap(),
            b"n1"
        );
        assert_eq!(
            fs::read(fx.runtime.join("sessions/sess-legacy-1/artifacts/note.bin")).unwrap(),
            b"l1"
        );
        assert_eq!(
            fs::read(fx.runtime.join("sessions/sess-legacy-2/artifacts/note.bin")).unwrap(),
            b"l2"
        );
        // Derived caches must be invalidated so `SessionMetadataStore` and search
        // rebuild with all merged sessions included.
        assert!(!fx.runtime.join("sessions/index.json").exists());
        assert!(!fx
            .runtime
            .join("sessions/product-search-v1.sqlite")
            .exists());
    }

    #[test]
    fn remote_runtime_migration_same_id_conflict_preserves_both_copies_and_rewrites_ids() {
        let fx = RemoteMigrationFixture::new();
        write_rich_session(
            &fx.legacy.join("sessions"),
            "sess-dup",
            "Legacy Duplicate",
            "legacy-copy",
        );
        write_rich_session(
            &fx.runtime.join("sessions"),
            "sess-dup",
            "Current Duplicate",
            "dest-copy",
        );
        let expected_hash8 = tree_fingerprint_hex8(&fx.legacy.join("sessions/sess-dup")).unwrap();
        let expected_preserved_id = format!("sess-dup-legacy-{expected_hash8}");
        let dest_meta_before =
            fs::read(fx.runtime.join("sessions/sess-dup/metadata.json")).unwrap();
        let dest_turn_before =
            fs::read(fx.runtime.join("sessions/sess-dup/turns/turn-0000.json")).unwrap();

        let resolved = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);

        assert_eq!(resolved, fx.runtime);
        assert!(!fx.legacy.exists());

        // Destination copy must be byte-for-byte untouched.
        assert_eq!(
            fs::read(fx.runtime.join("sessions/sess-dup/metadata.json")).unwrap(),
            dest_meta_before
        );
        assert_eq!(
            fs::read(fx.runtime.join("sessions/sess-dup/turns/turn-0000.json")).unwrap(),
            dest_turn_before
        );
        assert_eq!(
            fs::read(fx.runtime.join("sessions/sess-dup/artifacts/note.bin")).unwrap(),
            b"dest-copy"
        );

        // Legacy copy must be preserved under its distinct ID with consistent internal IDs
        // and all unknown/raw data intact.
        let preserved_dir = fx.runtime.join("sessions").join(&expected_preserved_id);
        assert!(preserved_dir.is_dir());
        let preserved_meta = read_json(&preserved_dir.join("metadata.json"));
        assert_eq!(preserved_meta["sessionId"], expected_preserved_id);
        assert_eq!(preserved_meta["sessionName"], "Legacy Duplicate");
        assert_eq!(
            preserved_meta["unknownFutureField"]["marker"],
            "legacy-copy"
        );
        assert_eq!(
            read_json(&preserved_dir.join("turns/turn-0000.json"))["sessionId"],
            expected_preserved_id
        );
        assert_eq!(
            read_json(&preserved_dir.join("turn-catalog.json"))["sessionId"],
            expected_preserved_id
        );
        assert_eq!(
            read_json(&preserved_dir.join("evidence-ledger.json"))["session_id"],
            expected_preserved_id
        );
        assert_eq!(
            read_json(&preserved_dir.join("evidence-ledger.json"))["events"][0]["session_id"],
            expected_preserved_id
        );
        assert_eq!(
            read_json(&preserved_dir.join("token-anchors.json"))["session_id"],
            expected_preserved_id
        );
        assert_eq!(
            read_json(&preserved_dir.join("usage-context.json"))["sessionId"],
            expected_preserved_id
        );
        assert_eq!(
            read_json(&preserved_dir.join("snapshots/skill-agent-0000.json"))["session_id"],
            expected_preserved_id
        );
        assert_eq!(
            read_json(&preserved_dir.join("state.json"))["snapshot_session_id"],
            "snap-legacy-copy"
        );
        assert_eq!(
            fs::read(preserved_dir.join("artifacts/note.bin")).unwrap(),
            b"legacy-copy"
        );
        assert!(!fx.runtime.join(LEGACY_MIGRATION_STAGING_DIR).exists());
    }

    #[test]
    #[cfg(unix)]
    fn remote_runtime_migration_keeps_distinct_unix_artifact_names() {
        let fx = RemoteMigrationFixture::new();
        let legacy = fx.legacy.join("sessions/dup");
        fs::create_dir_all(legacy.join("artifacts")).unwrap();
        fs::create_dir_all(fx.runtime.join("sessions/dup")).unwrap();
        fs::write(legacy.join("artifacts/note"), b"nested").unwrap();
        fs::write(legacy.join(r"artifacts\note"), b"literal").unwrap();
        let preserved = fx.runtime.join("sessions").join(format!(
            "dup-legacy-{}",
            tree_fingerprint_hex8(&legacy).unwrap()
        ));

        assert_eq!(
            fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root),
            fx.runtime
        );
        assert_eq!(
            fs::read(preserved.join("artifacts/note")).unwrap(),
            b"nested"
        );
        assert_eq!(
            fs::read(preserved.join(r"artifacts\note")).unwrap(),
            b"literal"
        );
    }

    #[test]
    #[cfg(unix)]
    fn remote_runtime_migration_preserves_dangling_links_and_unrelated_staging_files() {
        let fx = RemoteMigrationFixture::new();
        let dest = fx.runtime.join("sessions");
        let staging = fx.runtime.join(LEGACY_MIGRATION_STAGING_DIR);
        fs::create_dir_all(&dest).unwrap();
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("other.tmp"), b"other").unwrap();
        fs::create_dir_all(fx.legacy.join("sessions")).unwrap();
        fs::write(fx.legacy.join("sessions/note.txt"), b"legacy").unwrap();
        let hash = super::bytes_fingerprint_hex8(b"legacy");
        let first = dest.join("note.txt");
        let second = dest.join(format!("note-legacy-{hash}.txt"));
        for link in [&first, &second] {
            std::os::unix::fs::symlink("unavailable", link).unwrap();
        }

        let root = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);
        assert_eq!(root, fx.runtime);
        assert!(first.is_symlink() && second.is_symlink());
        assert_eq!(
            fs::read(dest.join(format!("note-legacy-{hash}-2.txt"))).unwrap(),
            b"legacy"
        );
        assert_eq!(fs::read(staging.join("other.tmp")).unwrap(), b"other");
    }

    #[test]
    #[cfg(unix)]
    fn remote_runtime_migration_refuses_linked_staging_before_moving_sessions() {
        let fx = RemoteMigrationFixture::new();
        fs::create_dir_all(fx.legacy.join("sessions/one")).unwrap();
        fs::create_dir_all(fx.runtime.join("sessions")).unwrap();
        let other = fx.runtime.join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("keep.tmp"), b"keep").unwrap();
        std::os::unix::fs::symlink(&other, fx.runtime.join(LEGACY_MIGRATION_STAGING_DIR)).unwrap();

        let root = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);
        assert!(other.join("keep.tmp").is_file());
        assert_eq!(root, fx.legacy);
        assert!(fx.legacy.join("sessions/one").is_dir());
    }

    #[test]
    fn remote_runtime_migration_interrupted_mid_batch_resumes_safely() {
        let fx = RemoteMigrationFixture::new();
        write_rich_session(&fx.legacy.join("sessions"), "sess-1", "Session 1", "s1");
        write_rich_session(&fx.legacy.join("sessions"), "sess-2", "Session 2", "s2");
        write_rich_session(&fx.runtime.join("sessions"), "sess-0", "Session 0", "s0");
        // Also leave a sibling snapshots directory in legacy to verify it is not split
        // away before sessions merge completes.
        fs::create_dir_all(fx.legacy.join("snapshots")).unwrap();
        fs::write(fx.legacy.join("snapshots/blob"), b"snap-data").unwrap();

        // Interrupt after moving `sess-1` and before moving `sess-2`.
        let mut fault = MigrationFaultHook::trigger_once(MigrationFaultPoint::BeforeSessionEntry(
            "sess-2".to_string(),
        ));
        let first = migrate_legacy_remote_runtime_dir(&fx.legacy, &fx.runtime, &mut fault);

        assert_eq!(first, fx.legacy);
        assert!(fx.runtime.join("sessions/sess-0/metadata.json").is_file());
        assert!(fx.runtime.join("sessions/sess-1/metadata.json").is_file());
        assert!(!fx.legacy.join("sessions/sess-1").exists());
        assert!(fx.legacy.join("sessions/sess-2/metadata.json").is_file());
        assert!(fx.legacy.join("snapshots/blob").is_file());

        // Re-run cleanly after interruption.
        let second = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);

        assert_eq!(second, fx.runtime);
        assert!(!fx.legacy.exists());
        assert!(fx.runtime.join("sessions/sess-0/metadata.json").is_file());
        assert!(fx.runtime.join("sessions/sess-1/metadata.json").is_file());
        assert!(fx.runtime.join("sessions/sess-2/metadata.json").is_file());
        assert_eq!(
            fs::read(fx.runtime.join("snapshots/blob")).unwrap(),
            b"snap-data"
        );
    }

    #[test]
    fn remote_runtime_migration_interrupted_during_conflict_staging_and_commit_resumes_without_duplicates(
    ) {
        // Case A: Interrupted after staging the conflict copy, before atomic rename.
        {
            let fx = RemoteMigrationFixture::new();
            write_rich_session(
                &fx.legacy.join("sessions"),
                "sess-dup",
                "Legacy",
                "legacy-a",
            );
            write_rich_session(&fx.runtime.join("sessions"), "sess-dup", "Dest", "dest-a");
            let hash8 = tree_fingerprint_hex8(&fx.legacy.join("sessions/sess-dup")).unwrap();
            let preserved_id = format!("sess-dup-legacy-{hash8}");

            let mut fault = MigrationFaultHook::trigger_once(
                MigrationFaultPoint::AfterConflictStaging("sess-dup".to_string()),
            );
            let first = migrate_legacy_remote_runtime_dir(&fx.legacy, &fx.runtime, &mut fault);
            assert_eq!(first, fx.legacy);
            assert!(fx.legacy.join("sessions/sess-dup/metadata.json").is_file());
            assert!(fx
                .runtime
                .join(LEGACY_MIGRATION_STAGING_DIR)
                .join(format!("{preserved_id}.tmp"))
                .is_dir());
            assert!(!fx.runtime.join("sessions").join(&preserved_id).exists());

            let second = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);
            assert_eq!(second, fx.runtime);
            assert!(!fx.legacy.exists());
            assert!(fx.runtime.join("sessions/sess-dup/metadata.json").is_file());
            assert!(fx
                .runtime
                .join("sessions")
                .join(&preserved_id)
                .join("metadata.json")
                .is_file());
            assert!(!fx.runtime.join(LEGACY_MIGRATION_STAGING_DIR).exists());
        }

        // Case B: Interrupted right after atomic rename into destination, BEFORE removing source.
        {
            let fx = RemoteMigrationFixture::new();
            write_rich_session(
                &fx.legacy.join("sessions"),
                "sess-dup",
                "Legacy",
                "legacy-b",
            );
            write_rich_session(&fx.runtime.join("sessions"), "sess-dup", "Dest", "dest-b");
            let hash8 = tree_fingerprint_hex8(&fx.legacy.join("sessions/sess-dup")).unwrap();
            let preserved_id = format!("sess-dup-legacy-{hash8}");

            let mut fault = MigrationFaultHook::trigger_once(
                MigrationFaultPoint::AfterConflictCommit("sess-dup".to_string()),
            );
            let first = migrate_legacy_remote_runtime_dir(&fx.legacy, &fx.runtime, &mut fault);
            assert_eq!(first, fx.legacy);
            // Both source AND committed preserved destination exist right after the crash.
            assert!(fx.legacy.join("sessions/sess-dup/metadata.json").is_file());
            assert!(fx
                .runtime
                .join("sessions")
                .join(&preserved_id)
                .join("metadata.json")
                .is_file());

            // Re-run must recognize the already-committed copy and NOT create `-2`.
            let second = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);
            assert_eq!(second, fx.runtime);
            assert!(!fx.legacy.exists());

            let mut session_dirs: Vec<String> = fs::read_dir(fx.runtime.join("sessions"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            session_dirs.sort();
            assert_eq!(session_dirs, vec!["sess-dup".to_string(), preserved_id]);
        }
    }

    #[test]
    fn remote_runtime_migration_preserves_conflicting_non_rebuildable_root_file() {
        let fx = RemoteMigrationFixture::new();
        fs::create_dir_all(fx.legacy.join("sessions")).unwrap();
        fs::create_dir_all(fx.runtime.join("sessions")).unwrap();
        fs::write(
            fx.legacy.join("sessions/.external-session-index.json"),
            b"{\"source\":\"legacy\"}",
        )
        .unwrap();
        fs::write(
            fx.runtime.join("sessions/.external-session-index.json"),
            b"{\"source\":\"dest\"}",
        )
        .unwrap();

        let resolved = fx.pm.remote_workspace_runtime_root(fx.host, fx.remote_root);

        assert_eq!(resolved, fx.runtime);
        assert!(!fx.legacy.exists());
        assert_eq!(
            fs::read(fx.runtime.join("sessions/.external-session-index.json")).unwrap(),
            b"{\"source\":\"dest\"}"
        );
        let preserved: Vec<_> = fs::read_dir(fx.runtime.join("sessions"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".external-session-index-legacy-"))
            .collect();
        assert_eq!(preserved.len(), 1);
        assert_eq!(
            fs::read(fx.runtime.join("sessions").join(&preserved[0])).unwrap(),
            b"{\"source\":\"legacy\"}"
        );
    }

    #[cfg(feature = "agent-runtime")]
    #[tokio::test]
    async fn persistence_manager_reads_all_merged_and_conflicting_remote_sessions() {
        use crate::agentic::persistence::PersistenceManager;
        use crate::service::WorkspaceRuntimeService;
        use std::sync::Arc;

        let fx = RemoteMigrationFixture::new();
        let pm = Arc::new(fx.pm);
        let runtime_service = WorkspaceRuntimeService::new(pm.clone());
        let persistence = PersistenceManager::new(pm.clone()).expect("persistence manager");

        // Destination already exists with one unique session and one conflicting session,
        // plus an existing `index.json` that only indexes destination sessions.
        write_rich_session(
            &fx.runtime.join("sessions"),
            "sess-dest-only",
            "Dest Only",
            "dest-only",
        );
        write_rich_session(
            &fx.runtime.join("sessions"),
            "sess-conflict",
            "Dest Conflict",
            "dest-conflict",
        );
        let initial_dest_page = persistence
            .list_session_metadata_page(&fx.runtime.join("sessions"), None, 20)
            .await
            .expect("initial destination index should build");
        assert_eq!(initial_dest_page.sessions.len(), 2);
        assert!(fx.runtime.join("sessions/index.json").is_file());

        // Legacy directory has one unique session and one conflicting session.
        write_rich_session(
            &fx.legacy.join("sessions"),
            "sess-legacy-only",
            "Legacy Only",
            "legacy-only",
        );
        write_rich_session(
            &fx.legacy.join("sessions"),
            "sess-conflict",
            "Legacy Conflict",
            "legacy-conflict",
        );
        let hash8 = tree_fingerprint_hex8(&fx.legacy.join("sessions/sess-conflict")).unwrap();
        let preserved_conflict_id = format!("sess-conflict-legacy-{hash8}");

        // Resolving the remote workspace triggers migration and merges all sessions.
        let sessions_dir = runtime_service
            .context_for_remote_workspace(fx.host, fx.remote_root)
            .sessions_dir;
        assert_eq!(sessions_dir, fx.runtime.join("sessions"));
        assert!(!fx.legacy.exists());

        // Paging read must rebuild the invalidated index and expose all 4 sessions.
        let page = persistence
            .list_session_metadata_page(&sessions_dir, None, 20)
            .await
            .expect("merged session catalog page should load");
        let mut ids: Vec<String> = page
            .sessions
            .iter()
            .map(|row| row.session_id.clone())
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                "sess-conflict".to_string(),
                preserved_conflict_id.clone(),
                "sess-dest-only".to_string(),
                "sess-legacy-only".to_string(),
            ]
        );

        // Verify turns load cleanly for BOTH copies of the conflicting ID and both unique sessions.
        for (sid, expected_text) in [
            ("sess-dest-only", "hello dest-only"),
            ("sess-legacy-only", "hello legacy-only"),
            ("sess-conflict", "hello dest-conflict"),
            (preserved_conflict_id.as_str(), "hello legacy-conflict"),
        ] {
            let turns = persistence
                .load_session_turns(&sessions_dir, sid)
                .await
                .unwrap_or_else(|err| panic!("turns for {sid} should load: {err}"));
            assert_eq!(turns.len(), 1, "expected 1 turn for {sid}");
            assert_eq!(turns[0].session_id, sid);
            assert_eq!(turns[0].user_message.content, expected_text);
        }
    }
}
