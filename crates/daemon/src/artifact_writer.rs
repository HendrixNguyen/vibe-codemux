//! Publish ticket handoff artifacts below a daemon-owned project root.
//!
//! The caller selects `artifact_root`; this module never accepts an artifact
//! path from IPC. It only publishes `.fleet/artifacts/<ticket-id>/spec.md`
//! and `diff-attempt-<n>.{patch,json}`.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// The immutable inputs recorded in a ticket's handoff artifact.
#[derive(Clone, Copy, Debug)]
pub struct ArtifactSpec<'a> {
    pub ticket_id: &'a str,
    pub prompt: &'a str,
    pub harness_id: &'a str,
    pub base_branch: &'a str,
    pub constraints: &'a str,
}

/// A completed publication. A cleanup warning does not invalidate `path`.
#[derive(Debug)]
pub struct PublishedSpec {
    pub path: PathBuf,
    pub cleanup_warning: Option<CleanupWarning>,
}

/// The published artifact remains valid, but its temporary hard link may need cleanup.
#[derive(Debug)]
pub struct CleanupWarning {
    pub temporary: PathBuf,
    pub error: io::Error,
}

/// Metadata accompanying an immutable `diff-attempt-<n>.patch` snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSnapshotMetadata {
    pub base_oid: String,
    pub head_oid: String,
    pub dirty: bool,
    pub stats: core_protocol::TicketDiff,
    pub attempt: u8,
}

/// A completed diff snapshot publication. Cleanup warnings do not invalidate the paths.
#[derive(Debug)]
pub struct PublishedDiffSnapshot {
    pub patch_path: PathBuf,
    pub metadata_path: PathBuf,
    pub cleanup_warnings: Vec<CleanupWarning>,
}

/// Publishes one complete, previously absent `spec.md` below `artifact_root`.
///
/// `artifact_root` is a trusted, daemon-selected root outside the tracked
/// checkout. Existing path components below it must be ordinary directories;
/// symlinks (and Windows reparse points) are rejected. The caller must keep
/// that private directory and its parents stable during publication. The
/// final publish uses a hard link on the same filesystem, so a collision
/// never replaces an artifact. Filesystems without hard links fail closed.
/// Once linked, cleanup failure is returned as a warning, not a publish error.
pub fn publish_spec(artifact_root: &Path, spec: &ArtifactSpec<'_>) -> io::Result<PublishedSpec> {
    publish_spec_with_cleanup(artifact_root, spec, |path| fs::remove_file(path))
}

fn publish_spec_with_cleanup(
    artifact_root: &Path,
    spec: &ArtifactSpec<'_>,
    cleanup: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<PublishedSpec> {
    validate(spec)?;
    let ticket = ensure_ticket_directory(artifact_root, spec.ticket_id)?;
    let content = render(spec);
    publish_bytes_with_cleanup(&ticket, "spec.md", ".spec", content.as_bytes(), cleanup)
}

/// Publishes an immutable diff snapshot (`diff-attempt-<n>.patch` and
/// `diff-attempt-<n>.json`) below `artifact_root`. Never overwrites existing
/// snapshots and rolls back the `.patch` file if publishing `.json` fails.
pub fn publish_diff_snapshot(
    artifact_root: &Path,
    ticket_id: &str,
    patch: &[u8],
    metadata: &DiffSnapshotMetadata,
) -> io::Result<PublishedDiffSnapshot> {
    publish_diff_snapshot_with_hooks(
        artifact_root,
        ticket_id,
        patch,
        metadata,
        |ticket_dir, filename, temp_prefix, content| {
            publish_bytes_with_cleanup(ticket_dir, filename, temp_prefix, content, |path| {
                fs::remove_file(path)
            })
        },
    )
}

fn publish_diff_snapshot_with_hooks(
    artifact_root: &Path,
    ticket_id: &str,
    patch: &[u8],
    metadata: &DiffSnapshotMetadata,
    mut publish_file: impl FnMut(&Path, &str, &str, &[u8]) -> io::Result<PublishedSpec>,
) -> io::Result<PublishedDiffSnapshot> {
    validate_ticket_id(ticket_id)?;
    if metadata.attempt == 0 {
        return Err(invalid("snapshot attempt must be >= 1"));
    }
    for value in [&metadata.base_oid, &metadata.head_oid] {
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err(invalid(
                "base_oid and head_oid must be non-empty single-line text",
            ));
        }
    }
    let mut metadata_bytes = serde_json::to_vec_pretty(metadata)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    metadata_bytes.push(b'\n');

    let ticket_dir = ensure_ticket_directory(artifact_root, ticket_id)?;
    let patch_name = format!("diff-attempt-{}.patch", metadata.attempt);
    let json_name = format!("diff-attempt-{}.json", metadata.attempt);

    let patch_pub = publish_file(&ticket_dir, &patch_name, ".diff-patch", patch)?;
    let json_pub = match publish_file(&ticket_dir, &json_name, ".diff-json", &metadata_bytes) {
        Ok(published) => published,
        Err(error) => {
            if let Err(cleanup) = fs::remove_file(&patch_pub.path) {
                return Err(io::Error::other(format!(
                    "{error}; could not roll back patch artifact: {cleanup}"
                )));
            }
            let _ = fs::remove_dir(&ticket_dir);
            return Err(error);
        }
    };

    let mut cleanup_warnings = Vec::new();
    if let Some(warning) = patch_pub.cleanup_warning {
        cleanup_warnings.push(warning);
    }
    if let Some(warning) = json_pub.cleanup_warning {
        cleanup_warnings.push(warning);
    }
    Ok(PublishedDiffSnapshot {
        patch_path: patch_pub.path,
        metadata_path: json_pub.path,
        cleanup_warnings,
    })
}

/// Scans `<artifact_root>/.fleet/artifacts/<ticket-id>/` (without creating any
/// directories) and returns the highest existing `diff-attempt-<n>.{patch,json}`
/// attempt number, or `0` if none exist.
pub fn highest_diff_attempt(artifact_root: &Path, ticket_id: &str) -> io::Result<u8> {
    validate_ticket_id(ticket_id)?;
    let mut dir = artifact_root.to_path_buf();
    for component in [Some(".fleet"), Some("artifacts"), Some(ticket_id)]
        .into_iter()
        .flatten()
    {
        match ensure_directory(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        }
        dir.push(component);
    }
    match ensure_directory(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }

    let mut max_attempt = 0u8;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("diff-attempt-") else {
            continue;
        };
        let Some(digits) = rest
            .strip_suffix(".patch")
            .or_else(|| rest.strip_suffix(".json"))
        else {
            continue;
        };
        if digits.is_empty()
            || digits.starts_with('0')
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        if let Ok(attempt) = digits.parse::<u8>() {
            max_attempt = max_attempt.max(attempt);
        }
    }
    Ok(max_attempt)
}

fn publish_bytes_with_cleanup(
    ticket_dir: &Path,
    filename: &str,
    temp_prefix: &str,
    content: &[u8],
    cleanup: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<PublishedSpec> {
    let destination = ticket_dir.join(filename);
    let temporary = create_complete_temporary(ticket_dir, temp_prefix, content)?;

    match fs::hard_link(&temporary, &destination) {
        Ok(()) => {
            let cleanup_warning = cleanup(&temporary)
                .err()
                .map(|error| CleanupWarning { temporary, error });
            Ok(PublishedSpec {
                path: destination,
                cleanup_warning,
            })
        }
        Err(error) => {
            let _ = cleanup(&temporary);
            Err(error)
        }
    }
}

fn ensure_ticket_directory(artifact_root: &Path, ticket_id: &str) -> io::Result<PathBuf> {
    validate_ticket_id(ticket_id)?;
    ensure_directory(artifact_root)?;
    let fleet = ensure_child_directory(artifact_root, ".fleet")?;
    let artifacts = ensure_child_directory(&fleet, "artifacts")?;
    ensure_child_directory(&artifacts, ticket_id)
}

fn validate_ticket_id(ticket_id: &str) -> io::Result<()> {
    let valid_ticket = ticket_id.strip_prefix("T-").is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    });
    if !valid_ticket {
        return Err(invalid("ticket ID must have the form T-104"));
    }
    Ok(())
}

fn validate(spec: &ArtifactSpec<'_>) -> io::Result<()> {
    validate_ticket_id(spec.ticket_id)?;
    for value in [spec.harness_id, spec.base_branch] {
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err(invalid(
                "harness ID and base branch must be non-empty single-line text",
            ));
        }
    }
    Ok(())
}

fn render(spec: &ArtifactSpec<'_>) -> String {
    format!(
        "# Ticket specification\n\n- Ticket ID: {}\n- Harness ID: {}\n- Base branch: {}\n\n## Prompt\n\n{}\n\n## Constraints\n\n{}\n",
        spec.ticket_id, spec.harness_id, spec.base_branch, spec.prompt, spec.constraints
    )
}

fn ensure_child_directory(parent: &Path, child: &str) -> io::Result<PathBuf> {
    let path = parent.join(child);
    match fs::create_dir(&path) {
        Ok(()) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            ensure_directory(&path)?;
            Ok(path)
        }
        Err(error) => Err(error),
    }
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Err(invalid(
            "artifact path component must be an ordinary directory",
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn create_complete_temporary(ticket: &Path, prefix: &str, content: &[u8]) -> io::Result<PathBuf> {
    for _ in 0..128 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = ticket.join(format!("{prefix}-{}-{sequence}.tmp", process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = file.write_all(content).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        return Ok(temporary);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate temporary artifact file",
    ))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::{Arc, Barrier},
        thread,
    };

    use tempfile::tempdir;

    use super::{
        ArtifactSpec, DiffSnapshotMetadata, highest_diff_attempt, publish_diff_snapshot,
        publish_diff_snapshot_with_hooks, publish_spec, publish_spec_with_cleanup,
    };

    fn spec() -> ArtifactSpec<'static> {
        ArtifactSpec {
            ticket_id: "T-18",
            prompt: "Implement only AFM-18.",
            harness_id: "codex",
            base_branch: "main",
            constraints: "Keep the change small.",
        }
    }

    #[test]
    fn publishes_the_complete_deterministic_spec_at_the_fixed_suffix() {
        let fixture = tempdir().unwrap();

        let published = publish_spec(fixture.path(), &spec()).unwrap();

        assert!(published.cleanup_warning.is_none());
        assert_eq!(
            published.path,
            fixture.path().join(".fleet/artifacts/T-18/spec.md")
        );
        assert_eq!(
            fs::read_to_string(published.path).unwrap(),
            "# Ticket specification\n\n- Ticket ID: T-18\n- Harness ID: codex\n- Base branch: main\n\n## Prompt\n\nImplement only AFM-18.\n\n## Constraints\n\nKeep the change small.\n"
        );
    }

    #[test]
    fn cleanup_failure_after_link_reports_published_path_and_warning() {
        let fixture = tempdir().unwrap();
        let published = publish_spec_with_cleanup(fixture.path(), &spec(), |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected cleanup failure",
            ))
        })
        .unwrap();

        assert_eq!(
            published.path,
            fixture.path().join(".fleet/artifacts/T-18/spec.md")
        );
        let warning = published.cleanup_warning.unwrap();
        assert_eq!(warning.error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(warning.error.to_string(), "injected cleanup failure");
        assert_eq!(warning.temporary.parent(), published.path.parent());
        assert!(warning.temporary.exists());
        assert_eq!(
            fs::read(&warning.temporary).unwrap(),
            fs::read(&published.path).unwrap()
        );
        assert_eq!(
            publish_spec(fixture.path(), &spec()).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            fs::read(&published.path).unwrap(),
            fs::read(&warning.temporary).unwrap()
        );
    }

    #[test]
    fn never_overwrites_an_existing_spec() {
        let fixture = tempdir().unwrap();
        let path = fixture.path().join(".fleet/artifacts/T-18");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("spec.md"), "do not replace").unwrap();

        let error = publish_spec(fixture.path(), &spec()).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(path.join("spec.md")).unwrap(),
            "do not replace"
        );
    }

    #[test]
    fn rejects_ticket_ids_outside_the_t_numeric_grammar() {
        let fixture = tempdir().unwrap();
        for ticket_id in ["", "T-", "T-x", "t-18", "T-18/escape", "../T-18"] {
            let mut invalid = spec();
            invalid.ticket_id = ticket_id;
            let error = publish_spec(fixture.path(), &invalid).unwrap_err();
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::InvalidInput,
                "{ticket_id:?}"
            );
        }
        assert!(!fixture.path().join(".fleet").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlinked_artifact_parent_without_writing_through_it() {
        use std::os::unix::fs::symlink;

        let fixture = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::create_dir(fixture.path().join(".fleet")).unwrap();
        symlink(outside.path(), fixture.path().join(".fleet/artifacts")).unwrap();

        let error = publish_spec(fixture.path(), &spec()).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!outside.path().join("T-18/spec.md").exists());
    }

    #[test]
    fn concurrent_publishers_leave_one_complete_spec_and_one_collision() {
        let fixture = tempdir().unwrap();
        let root = fixture.path().to_owned();
        let start = Arc::new(Barrier::new(2));
        let writers = (0..2)
            .map(|_| {
                let root = root.clone();
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    publish_spec(&root, &spec())
                })
            })
            .collect::<Vec<_>>();

        let results = writers
            .into_iter()
            .map(|writer| writer.join().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let published = results
            .iter()
            .find_map(|result| result.as_ref().ok())
            .unwrap();
        assert_eq!(published.path, root.join(".fleet/artifacts/T-18/spec.md"));
        assert!(published.cleanup_warning.is_none());
        assert_eq!(
            results
                .iter()
                .filter_map(|result| result.as_ref().err())
                .map(std::io::Error::kind)
                .collect::<Vec<_>>(),
            vec![std::io::ErrorKind::AlreadyExists]
        );
        assert_eq!(
            fs::read_to_string(root.join(".fleet/artifacts/T-18/spec.md")).unwrap(),
            "# Ticket specification\n\n- Ticket ID: T-18\n- Harness ID: codex\n- Base branch: main\n\n## Prompt\n\nImplement only AFM-18.\n\n## Constraints\n\nKeep the change small.\n"
        );
    }

    fn sample_metadata(attempt: u8) -> DiffSnapshotMetadata {
        DiffSnapshotMetadata {
            base_oid: "0123456789abcdef0123456789abcdef01234567".into(),
            head_oid: "fedcba9876543210fedcba9876543210fedcba98".into(),
            dirty: true,
            stats: core_protocol::TicketDiff {
                added: 4,
                removed: 1,
                files_changed: 2,
            },
            attempt,
        }
    }

    #[test]
    fn tc_44_04_publishes_immutable_diff_snapshot_and_enforces_safety_guards() {
        let fixture = tempdir().unwrap();
        let meta = sample_metadata(1);
        let patch = b"diff --git a/foo.rs b/foo.rs\n+hello\n";

        let published = publish_diff_snapshot(fixture.path(), "T-44", patch, &meta).unwrap();
        assert!(published.cleanup_warnings.is_empty());
        assert_eq!(
            published.patch_path,
            fixture
                .path()
                .join(".fleet/artifacts/T-44/diff-attempt-1.patch")
        );
        assert_eq!(
            published.metadata_path,
            fixture
                .path()
                .join(".fleet/artifacts/T-44/diff-attempt-1.json")
        );
        assert_eq!(fs::read(&published.patch_path).unwrap(), patch);
        let parsed: DiffSnapshotMetadata =
            serde_json::from_slice(&fs::read(&published.metadata_path).unwrap()).unwrap();
        assert_eq!(parsed, meta);

        // Second call at same attempt must fail without overwriting.
        let collision =
            publish_diff_snapshot(fixture.path(), "T-44", b"overwrite", &meta).unwrap_err();
        assert_eq!(collision.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&published.patch_path).unwrap(), patch);

        // Invalid ticket ID and attempt == 0 are rejected.
        assert_eq!(
            publish_diff_snapshot(fixture.path(), "bad-id", patch, &meta)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            publish_diff_snapshot(fixture.path(), "T-44", patch, &sample_metadata(0))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let symlink_root = tempdir().unwrap();
            let outside = tempdir().unwrap();
            fs::create_dir(symlink_root.path().join(".fleet")).unwrap();
            symlink(outside.path(), symlink_root.path().join(".fleet/artifacts")).unwrap();
            let err = publish_diff_snapshot(symlink_root.path(), "T-44", patch, &meta).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(!outside.path().join("T-44/diff-attempt-1.patch").exists());
        }
    }

    #[test]
    fn tc_44_05_rolls_back_patch_on_json_failure_and_scans_highest_attempt() {
        let fixture = tempdir().unwrap();
        // Existing spec.md must remain untouched if snapshot publication fails.
        publish_spec(
            fixture.path(),
            &ArtifactSpec {
                ticket_id: "T-44",
                prompt: "Keep spec",
                harness_id: "codex",
                base_branch: "main",
                constraints: "None",
            },
        )
        .unwrap();

        let err = publish_diff_snapshot_with_hooks(
            fixture.path(),
            "T-44",
            b"patch",
            &sample_metadata(1),
            |ticket_dir, filename, temp_prefix, content| {
                if filename.ends_with(".json") {
                    return Err(std::io::Error::other("injected json publish failure"));
                }
                super::publish_bytes_with_cleanup(
                    ticket_dir,
                    filename,
                    temp_prefix,
                    content,
                    |path| fs::remove_file(path),
                )
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("injected json publish failure"));
        let ticket_dir = fixture.path().join(".fleet/artifacts/T-44");
        assert!(!ticket_dir.join("diff-attempt-1.patch").exists());
        assert!(!ticket_dir.join("diff-attempt-1.json").exists());
        assert!(ticket_dir.join("spec.md").exists());

        // highest_diff_attempt on missing ticket dir returns 0 without creating dirs.
        assert_eq!(highest_diff_attempt(fixture.path(), "T-99").unwrap(), 0);
        assert!(!fixture.path().join(".fleet/artifacts/T-99").exists());

        // Canonical positive digits only; ignore leading-zero names.
        fs::write(ticket_dir.join("diff-attempt-01.patch"), b"ignored").unwrap();
        fs::write(ticket_dir.join("diff-attempt-0.patch"), b"ignored").unwrap();
        assert_eq!(highest_diff_attempt(fixture.path(), "T-44").unwrap(), 0);

        fs::write(ticket_dir.join("diff-attempt-2.patch"), b"valid").unwrap();
        assert_eq!(highest_diff_attempt(fixture.path(), "T-44").unwrap(), 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let symlink_root = tempdir().unwrap();
            let outside = tempdir().unwrap();
            fs::create_dir(symlink_root.path().join(".fleet")).unwrap();
            symlink(outside.path(), symlink_root.path().join(".fleet/artifacts")).unwrap();
            assert_eq!(
                highest_diff_attempt(symlink_root.path(), "T-44")
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }
}
