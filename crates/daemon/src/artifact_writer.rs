//! Publish ticket handoff artifacts below a daemon-owned project root.
//!
//! The caller selects `artifact_root`; this module never accepts an artifact
//! path from IPC. It only publishes `.fleet/artifacts/<ticket-id>/spec.md`.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
};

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
    ensure_directory(artifact_root)?;

    let fleet = ensure_child_directory(artifact_root, ".fleet")?;
    let artifacts = ensure_child_directory(&fleet, "artifacts")?;
    let ticket = ensure_child_directory(&artifacts, spec.ticket_id)?;
    let destination = ticket.join("spec.md");
    let content = render(spec);
    let temporary = create_complete_temporary(&ticket, content.as_bytes())?;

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

fn validate(spec: &ArtifactSpec<'_>) -> io::Result<()> {
    let valid_ticket = spec.ticket_id.strip_prefix("T-").is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    });
    if !valid_ticket {
        return Err(invalid("ticket ID must have the form T-104"));
    }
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

fn create_complete_temporary(ticket: &Path, content: &[u8]) -> io::Result<PathBuf> {
    for _ in 0..128 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = ticket.join(format!(".spec-{}-{sequence}.tmp", process::id()));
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

    use super::{ArtifactSpec, publish_spec, publish_spec_with_cleanup};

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
}
