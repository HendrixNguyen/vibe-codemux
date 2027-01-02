//! Publish ticket handoff artifacts below a daemon-owned project root.
//!
//! The caller selects `artifact_root`; this module never accepts an artifact
//! path from IPC. It only publishes `.fleet/artifacts/<ticket-id>/spec.md`,
//! `diff-attempt-<n>.{patch,json}`, and `verification.log`.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(any(unix, windows))]
pub(crate) const VERIFICATION_LOG_CAP: u64 = 10 * 1024 * 1024;
#[cfg(any(unix, windows))]
pub(crate) const TRUNCATION_MARKER: &[u8] = b"\n=== verification.log truncated at 10 MiB cap ===\n";

#[cfg(any(unix, windows))]
pub(crate) struct VerificationLog {
    file: fs::File,
    path: PathBuf,
    budget: u64,
    truncated: bool,
}

#[cfg(any(unix, windows))]
pub(crate) fn open_verification_log(
    artifact_root: &Path,
    ticket_id: &str,
    attempt: u8,
) -> io::Result<VerificationLog> {
    open_verification_log_with_cap(artifact_root, ticket_id, attempt, VERIFICATION_LOG_CAP)
}

#[cfg(any(unix, windows))]
fn open_verification_log_with_cap(
    artifact_root: &Path,
    ticket_id: &str,
    attempt: u8,
    cap: u64,
) -> io::Result<VerificationLog> {
    if attempt == 0 {
        return Err(invalid("verification attempt must be at least 1"));
    }
    let dir = ensure_ticket_directory(artifact_root, ticket_id)?;
    let path = dir.join("verification.log");
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if is_link_or_reparse(&meta) || !meta.is_file() {
                return Err(invalid("verification.log must be a regular file"));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let mut options = OpenOptions::new();
    options.write(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }

    let file = options.open(&path)?;
    let meta = file.metadata()?;
    if is_link_or_reparse(&meta) || !meta.is_file() {
        return Err(invalid("verification.log must be a regular file"));
    }

    let existing = meta.len();
    let marker_len = TRUNCATION_MARKER.len() as u64;
    let max_body = cap.saturating_sub(marker_len);
    let truncated = existing > max_body;
    let budget = max_body.saturating_sub(existing);

    let mut log = VerificationLog {
        file,
        path,
        budget,
        truncated,
    };
    if !log.truncated {
        let header = if existing == 0 {
            format!("=== Attempt {attempt} ===\n")
        } else {
            format!("\n=== Attempt {attempt} ===\n")
        };
        log.append(header.as_bytes())?;
    }
    Ok(log)
}

#[cfg(any(unix, windows))]
impl VerificationLog {
    pub(crate) fn append(&mut self, chunk: &[u8]) -> io::Result<()> {
        if self.truncated || chunk.is_empty() {
            return Ok(());
        }
        let chunk_len = chunk.len() as u64;
        if chunk_len <= self.budget {
            self.file.write_all(chunk)?;
            self.budget -= chunk_len;
        } else {
            let take = self.budget as usize;
            if take > 0 {
                self.file.write_all(&chunk[..take])?;
            }
            self.file.write_all(TRUNCATION_MARKER)?;
            self.budget = 0;
            self.truncated = true;
        }
        Ok(())
    }

    pub(crate) fn truncated(&self) -> bool {
        self.truncated
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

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

const MAX_REVIEW_INPUT_BYTES: usize = 32 * 1024 * 1024;

/// Verified review input files read from `<artifact_root>/.fleet/artifacts/<ticket-id>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewInputs {
    pub spec: Vec<u8>,
    pub patch: Vec<u8>,
}

/// Publishes `<artifact_root>/.fleet/artifacts/<ticket-id>/review-attempt-<n>.json`.
///
/// Uses `0o600` temp file + fsync + `hard_link` publish, never overwrites an existing
/// review artifact, and rejects symlinks/reparse points on every path component.
pub fn publish_review_verdict(
    artifact_root: &Path,
    ticket_id: &str,
    attempt: u8,
    json: &[u8],
) -> io::Result<PublishedSpec> {
    validate_ticket_id(ticket_id)?;
    if attempt == 0 {
        return Err(invalid("review attempt must be >= 1"));
    }
    let ticket = ensure_ticket_directory(artifact_root, ticket_id)?;
    publish_bytes_with_cleanup(
        &ticket,
        &format!("review-attempt-{attempt}.json"),
        ".review-json",
        json,
        |path| fs::remove_file(path),
    )
}

/// Reads `spec.md` and `diff-attempt-<n>.patch` without creating directories.
///
/// Rejects symlinks/reparse points on every path component and fails with
/// `InvalidData` if either file exceeds 32 MiB.
pub fn read_review_inputs(
    artifact_root: &Path,
    ticket_id: &str,
    attempt: u8,
) -> io::Result<ReviewInputs> {
    validate_ticket_id(ticket_id)?;
    if attempt == 0 {
        return Err(invalid("review attempt must be >= 1"));
    }
    ensure_directory(artifact_root)?;
    let fleet = artifact_root.join(".fleet");
    ensure_directory(&fleet)?;
    let artifacts = fleet.join("artifacts");
    ensure_directory(&artifacts)?;
    let ticket_dir = artifacts.join(ticket_id);
    ensure_directory(&ticket_dir)?;

    let spec = read_regular_artifact_file(&ticket_dir.join("spec.md"))?;
    let patch =
        read_regular_artifact_file(&ticket_dir.join(format!("diff-attempt-{attempt}.patch")))?;
    Ok(ReviewInputs { spec, patch })
}

fn read_regular_artifact_file(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;

    let metadata = fs::symlink_metadata(path)?;
    if is_link_or_reparse(&metadata) || !metadata.is_file() {
        return Err(invalid("review input must be an ordinary regular file"));
    }
    if metadata.len() > MAX_REVIEW_INPUT_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "review input exceeds 32 MiB limit",
        ));
    }
    let file = fs::File::open(path)?;
    let mut buf = Vec::with_capacity(metadata.len() as usize);
    file.take((MAX_REVIEW_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_REVIEW_INPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "review input exceeds 32 MiB limit",
        ));
    }
    Ok(buf)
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

    #[cfg(any(unix, windows))]
    #[test]
    fn tc_45_15_verification_log_lives_under_artifact_root_only() {
        let root = tempdir().unwrap();
        let worktree = tempdir().unwrap();
        fs::write(worktree.path().join("marker.txt"), "keep").unwrap();

        let mut log = super::open_verification_log(root.path(), "T-45", 1).unwrap();
        log.append(b"hello log\n").unwrap();
        let expected_path = root.path().join(".fleet/artifacts/T-45/verification.log");
        assert_eq!(log.path(), expected_path);
        assert!(expected_path.is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&expected_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let entries: Vec<_> = fs::read_dir(worktree.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec!["marker.txt"]);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn tc_45_16_attempt_headers_append_and_preserve_history() {
        let root = tempdir().unwrap();
        assert_eq!(
            super::open_verification_log(root.path(), "T-45", 0)
                .err()
                .map(|e| e.kind()),
            Some(std::io::ErrorKind::InvalidInput)
        );

        let mut log1 = super::open_verification_log(root.path(), "T-45", 1).unwrap();
        log1.append(b"first output\n").unwrap();
        drop(log1);

        let mut log2 = super::open_verification_log(root.path(), "T-45", 2).unwrap();
        log2.append(b"second output\n").unwrap();
        drop(log2);

        let content =
            fs::read_to_string(root.path().join(".fleet/artifacts/T-45/verification.log")).unwrap();
        assert_eq!(
            content,
            "=== Attempt 1 ===\nfirst output\n\n=== Attempt 2 ===\nsecond output\n"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn tc_45_19_cap_boundaries_prefix_budget_and_reopen() {
        let marker_len = super::TRUNCATION_MARKER.len() as u64;
        // Straddling chunk writes exact prefix then marker.
        {
            let root = tempdir().unwrap();
            let cap = marker_len + 32;
            let mut log =
                super::open_verification_log_with_cap(root.path(), "T-45", 1, cap).unwrap();
            assert!(!log.truncated());
            // Header is "=== Attempt 1 ===\n" (18 bytes); remaining budget = 14 bytes.
            log.append(b"0123456789ABCDEFGH").unwrap();
            assert!(log.truncated());
            log.append(b"ignored-after-cap").unwrap();
            let bytes = fs::read(log.path()).unwrap();
            assert_eq!(bytes.len() as u64, cap);
            let expected = [
                b"=== Attempt 1 ===\n".as_slice(),
                b"0123456789ABCD".as_slice(),
                super::TRUNCATION_MARKER,
            ]
            .concat();
            assert_eq!(bytes, expected);
        }

        // Budget exactly 0 after header.
        {
            let root = tempdir().unwrap();
            let cap = marker_len + 18;
            let mut log =
                super::open_verification_log_with_cap(root.path(), "T-45", 1, cap).unwrap();
            assert!(!log.truncated());
            log.append(b"x").unwrap();
            assert!(log.truncated());
            let bytes = fs::read(log.path()).unwrap();
            assert_eq!(bytes.len() as u64, cap);
        }

        // Header longer than budget.
        {
            let root = tempdir().unwrap();
            let cap = marker_len + 5;
            let log = super::open_verification_log_with_cap(root.path(), "T-45", 1, cap).unwrap();
            assert!(log.truncated());
            let bytes = fs::read(log.path()).unwrap();
            assert!(bytes.len() as u64 <= cap);
        }

        // Reopening an already capped file writes nothing and is truncated.
        {
            let root = tempdir().unwrap();
            let cap = marker_len + 32;
            let mut log1 =
                super::open_verification_log_with_cap(root.path(), "T-45", 1, cap).unwrap();
            log1.append(b"0123456789ABCDEFGH").unwrap();
            let before = fs::read(log1.path()).unwrap();
            drop(log1);

            let mut log2 =
                super::open_verification_log_with_cap(root.path(), "T-45", 2, cap).unwrap();
            assert!(log2.truncated());
            log2.append(b"more").unwrap();
            assert_eq!(fs::read(log2.path()).unwrap(), before);
        }

        // Foreign file already over the cap is left untouched and marked truncated.
        {
            let root = tempdir().unwrap();
            let cap = marker_len + 20;
            let dir = root.path().join(".fleet/artifacts/T-45");
            fs::create_dir_all(&dir).unwrap();
            let foreign = vec![b'F'; (cap + 10) as usize];
            fs::write(dir.join("verification.log"), &foreign).unwrap();

            let mut log =
                super::open_verification_log_with_cap(root.path(), "T-45", 1, cap).unwrap();
            assert!(log.truncated());
            log.append(b"nope").unwrap();
            assert_eq!(fs::read(log.path()).unwrap(), foreign);
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn tc_45_24_verification_log_rejects_links_traversal_and_non_files() {
        let root = tempdir().unwrap();
        for bad in ["../x", "T-abc", ""] {
            assert_eq!(
                super::open_verification_log(root.path(), bad, 1)
                    .err()
                    .map(|e| e.kind()),
                Some(std::io::ErrorKind::InvalidInput)
            );
        }

        // Symlinked parent directory (.fleet/artifacts).
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_root = tempdir().unwrap();
            let outside = tempdir().unwrap();
            fs::create_dir(link_root.path().join(".fleet")).unwrap();
            symlink(outside.path(), link_root.path().join(".fleet/artifacts")).unwrap();
            assert_eq!(
                super::open_verification_log(link_root.path(), "T-45", 1)
                    .err()
                    .map(|e| e.kind()),
                Some(std::io::ErrorKind::InvalidInput)
            );
            assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
        }

        // Windows junction parent directory.
        #[cfg(windows)]
        {
            let link_root = tempdir().unwrap();
            let outside = tempdir().unwrap();
            fs::create_dir(link_root.path().join(".fleet")).unwrap();
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    link_root
                        .path()
                        .join(".fleet")
                        .join("artifacts")
                        .to_str()
                        .unwrap(),
                    outside.path().to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(
                super::open_verification_log(link_root.path(), "T-45", 1)
                    .err()
                    .map(|e| e.kind()),
                Some(std::io::ErrorKind::InvalidInput)
            );
            assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
        }

        // Symlinked leaf file.
        {
            let leaf_root = tempdir().unwrap();
            let target_dir = tempdir().unwrap();
            let target_file = target_dir.path().join("target.txt");
            fs::write(&target_file, b"untouched").unwrap();
            let ticket_dir = leaf_root.path().join(".fleet/artifacts/T-45");
            fs::create_dir_all(&ticket_dir).unwrap();
            let log_path = ticket_dir.join("verification.log");

            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target_file, &log_path).unwrap();
                assert_eq!(
                    super::open_verification_log(leaf_root.path(), "T-45", 1)
                        .err()
                        .map(|e| e.kind()),
                    Some(std::io::ErrorKind::InvalidInput)
                );
                assert_eq!(fs::read(&target_file).unwrap(), b"untouched");
            }
            #[cfg(windows)]
            {
                match std::os::windows::fs::symlink_file(&target_file, &log_path) {
                    Ok(()) => {
                        assert_eq!(
                            super::open_verification_log(leaf_root.path(), "T-45", 1)
                                .err()
                                .map(|e| e.kind()),
                            Some(std::io::ErrorKind::InvalidInput)
                        );
                        assert_eq!(fs::read(&target_file).unwrap(), b"untouched");
                    }
                    Err(e) if e.raw_os_error() == Some(1314) => {
                        eprintln!("tc_45_24 leaf symlink skipped: ERROR_PRIVILEGE_NOT_HELD");
                    }
                    Err(e) => panic!("unexpected symlink_file error: {e}"),
                }
            }
        }

        // Leaf is a directory.
        {
            let dir_root = tempdir().unwrap();
            let log_as_dir = dir_root
                .path()
                .join(".fleet/artifacts/T-45/verification.log");
            fs::create_dir_all(&log_as_dir).unwrap();
            assert_eq!(
                super::open_verification_log(dir_root.path(), "T-45", 1)
                    .err()
                    .map(|e| e.kind()),
                Some(std::io::ErrorKind::InvalidInput)
            );
        }

        // Leaf is a FIFO on Unix.
        #[cfg(unix)]
        {
            let fifo_root = tempdir().unwrap();
            let ticket_dir = fifo_root.path().join(".fleet/artifacts/T-45");
            fs::create_dir_all(&ticket_dir).unwrap();
            let fifo_path = ticket_dir.join("verification.log");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(
                super::open_verification_log(fifo_root.path(), "T-45", 1)
                    .err()
                    .map(|e| e.kind()),
                Some(std::io::ErrorKind::InvalidInput)
            );
        }
    }

    #[test]
    fn tc_47_28_publish_review_verdict_is_safe_and_immutable() {
        let fixture = tempdir().unwrap();
        assert_eq!(
            super::publish_review_verdict(
                fixture.path(),
                "T-47",
                1,
                b"{\"verdict\":\"APPROVE\"}\n"
            )
            .unwrap()
            .path,
            fixture
                .path()
                .join(".fleet/artifacts/T-47/review-attempt-1.json")
        );
        let expected = fixture
            .path()
            .join(".fleet/artifacts/T-47/review-attempt-1.json");
        assert_eq!(fs::read(&expected).unwrap(), b"{\"verdict\":\"APPROVE\"}\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&expected).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let dup = super::publish_review_verdict(fixture.path(), "T-47", 1, b"{}\n").unwrap_err();
        assert_eq!(dup.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&expected).unwrap(), b"{\"verdict\":\"APPROVE\"}\n");

        assert_eq!(
            super::publish_review_verdict(fixture.path(), "T-47", 0, b"{}")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            super::publish_review_verdict(fixture.path(), "../T-47", 1, b"{}")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_root = tempdir().unwrap();
            let outside = tempdir().unwrap();
            fs::create_dir(sym_root.path().join(".fleet")).unwrap();
            symlink(outside.path(), sym_root.path().join(".fleet/artifacts")).unwrap();
            assert_eq!(
                super::publish_review_verdict(sym_root.path(), "T-47", 1, b"{}")
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert!(!outside.path().join("T-47/review-attempt-1.json").exists());
        }
    }

    #[test]
    fn tc_47_29_read_review_inputs_rejects_links_missing_and_oversized() {
        let fixture = tempdir().unwrap();
        assert_eq!(
            super::read_review_inputs(fixture.path(), "T-47", 1)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(!fixture.path().join(".fleet").exists());

        publish_spec(
            fixture.path(),
            &ArtifactSpec {
                ticket_id: "T-47",
                prompt: "Spec body",
                harness_id: "codex",
                base_branch: "main",
                constraints: "None",
            },
        )
        .unwrap();
        assert_eq!(
            super::read_review_inputs(fixture.path(), "T-47", 1)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );

        publish_diff_snapshot(fixture.path(), "T-47", b"diff --git", &sample_metadata(1)).unwrap();
        let inputs = super::read_review_inputs(fixture.path(), "T-47", 1).unwrap();
        assert!(String::from_utf8_lossy(&inputs.spec).contains("Spec body"));
        assert_eq!(inputs.patch, b"diff --git");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym = tempdir().unwrap();
            let outside = tempdir().unwrap();
            let secret = outside.path().join("secret.txt");
            fs::write(&secret, b"secret").unwrap();
            let tdir = sym.path().join(".fleet/artifacts/T-47");
            fs::create_dir_all(&tdir).unwrap();
            symlink(&secret, tdir.join("spec.md")).unwrap();
            fs::write(tdir.join("diff-attempt-1.patch"), b"patch").unwrap();
            assert_eq!(
                super::read_review_inputs(sym.path(), "T-47", 1)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );

            // Symlinked patch file
            let sym_patch = tempdir().unwrap();
            let tdir2 = sym_patch.path().join(".fleet/artifacts/T-47");
            fs::create_dir_all(&tdir2).unwrap();
            fs::write(tdir2.join("spec.md"), b"spec").unwrap();
            symlink(&secret, tdir2.join("diff-attempt-1.patch")).unwrap();
            assert_eq!(
                super::read_review_inputs(sym_patch.path(), "T-47", 1)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );

            // Symlinked ticket directory
            let sym_dir = tempdir().unwrap();
            let outside_tdir = tempdir().unwrap();
            fs::write(outside_tdir.path().join("spec.md"), b"spec").unwrap();
            fs::write(outside_tdir.path().join("diff-attempt-1.patch"), b"patch").unwrap();
            fs::create_dir_all(sym_dir.path().join(".fleet/artifacts")).unwrap();
            symlink(
                outside_tdir.path(),
                sym_dir.path().join(".fleet/artifacts/T-47"),
            )
            .unwrap();
            assert_eq!(
                super::read_review_inputs(sym_dir.path(), "T-47", 1)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }

        // Oversized > 32 MiB
        let big = tempdir().unwrap();
        publish_spec(
            big.path(),
            &ArtifactSpec {
                ticket_id: "T-47",
                prompt: "Spec",
                harness_id: "codex",
                base_branch: "main",
                constraints: "None",
            },
        )
        .unwrap();
        let big_patch = big
            .path()
            .join(".fleet/artifacts/T-47/diff-attempt-1.patch");
        let f = fs::File::create(&big_patch).unwrap();
        f.set_len(32 * 1024 * 1024 + 1).unwrap();
        assert_eq!(
            super::read_review_inputs(big.path(), "T-47", 1)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}
