#![cfg(windows)]

use core_protocol::ProjectConfig;
use daemon::dependency_reuse::DependencyReuse;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::{
    fs,
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FileAttributeTagInfo, GetFileInformationByHandleEx,
    },
    System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT,
};

fn tag(path: &Path) -> u32 {
    let entry = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .unwrap();
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the handle stays open and info is writable with the required size.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            entry.as_raw_handle(),
            FileAttributeTagInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    assert_ne!(
        ok,
        0,
        "{}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    info.ReparseTag
}

#[test]
fn native_junction_batch_and_foreign_replacements() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo & 雪!");
    let wt = root.path().join("work tree %!");
    fs::create_dir(&wt).unwrap();
    for name in ["node_modules", ".venv", "nested/sub"] {
        fs::create_dir_all(repo.join(name)).unwrap();
        fs::write(repo.join(name).join("sentinel"), name).unwrap();
    }
    let prepare = |source: &Path, work: &Path, names: &[&str]| {
        DependencyReuse::prepare(
            source,
            work,
            &ProjectConfig {
                junction_paths: names.iter().map(PathBuf::from).collect(),
                ..Default::default()
            },
            &root.path().join("shared"),
        )
    };
    let mut nested = prepare(&repo, &wt, &["nested"]).unwrap();
    // Existing leaf, destination parent junction, and resolved source escape.
    for conflict in ["nested", "nested/sub"] {
        assert!(prepare(&repo, &wt, &["node_modules", conflict]).is_err());
        assert!(!wt.join("node_modules").exists());
    }
    let other = root.path().join("other");
    fs::create_dir(&other).unwrap();
    assert!(prepare(&wt, &other, &["nested"]).is_err());
    nested.cleanup().unwrap();
    let mut first = prepare(&repo, &wt, &["node_modules", ".venv"]).unwrap();
    for name in ["node_modules", ".venv"] {
        let path = wt.join(name);
        assert_eq!(
            fs::read_to_string(path.join("sentinel")).unwrap_or_else(|err| panic!(
                "{} read-through: {err}; target={:?}",
                path.display(),
                fs::read_link(&path)
            )),
            name
        );
        assert_eq!(tag(&path), IO_REPARSE_TAG_MOUNT_POINT, "{}", path.display());
    }
    fs::rename(wt.join("node_modules"), wt.join("moved")).unwrap();
    let mut second = prepare(&repo, &wt, &["node_modules"]).unwrap();
    first.cleanup().unwrap();
    first.cleanup().unwrap();
    assert_eq!(tag(&wt.join("moved")), IO_REPARSE_TAG_MOUNT_POINT);
    assert_eq!(tag(&wt.join("node_modules")), IO_REPARSE_TAG_MOUNT_POINT);
    assert!(wt.join(".venv").symlink_metadata().is_err());
    second.cleanup().unwrap();
    second.cleanup().unwrap();
    assert!(wt.join("node_modules").symlink_metadata().is_err());
    for name in ["node_modules", ".venv"] {
        assert_eq!(
            fs::read_to_string(repo.join(name).join("sentinel")).unwrap(),
            name
        );
    }
}
