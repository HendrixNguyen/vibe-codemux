use super::*;
use std::fs;
use std::os::unix::fs::symlink;

#[test]
fn failed_install_rolls_back_first_link_and_preserves_late_conflict() {
    let fixture = tempfile::tempdir().unwrap();
    let worktree = fixture.path().canonicalize().unwrap();
    let one = worktree.join("one");
    let two = worktree.join("two");
    let dependency = worktree.join("source-dependency");
    fs::create_dir(&dependency).unwrap();
    let plans = [one.as_path(), two.as_path()].map(|destination| {
        LinkPlan::new(
            &worktree,
            Path::new(destination.file_name().unwrap()),
            dependency.clone(),
        )
        .unwrap()
    });
    // Simulate a destination becoming occupied after the entire preflight.
    symlink(&dependency, &two).unwrap();
    let mut reuse = DependencyReuse {
        worktree,
        cargo_target: fixture.path().join("unused"),
        owned: Vec::new(),
    };
    assert_eq!(
        reuse.install(plans).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(one.symlink_metadata().is_err());
    assert_eq!(two.read_link().unwrap(), dependency);
    assert!(dependency.is_dir());
}
