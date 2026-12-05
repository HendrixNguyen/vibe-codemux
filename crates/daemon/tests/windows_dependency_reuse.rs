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
        GetVolumeInformationByHandleW,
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

fn assert_ntfs(path: &Path) {
    let dir = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .unwrap();
    let mut name = [0u16; 32];
    // SAFETY: dir remains open, name is writable, unused outputs are null.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            dir.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    let fs = String::from_utf16(&name[..name.iter().position(|&u| u == 0).unwrap()]).unwrap();
    assert_eq!(fs, "NTFS");
    eprintln!("fixture={} filesystem={fs}", path.display());
}

#[test]
#[ignore = "native acceptance: run explicitly under a standard user's token on local NTFS"]
fn standard_user_ntfs_acceptance() {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut raw = std::ptr::null_mut();
    // SAFETY: raw is a writable out-parameter; transfer the successful open to RAII.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0;
    // SAFETY: token stays live and the output matches the requested class.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            std::ptr::from_mut(&mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    assert_eq!(elevation.TokenIsElevated, 0, "elevated test process");

    // Inspect all groups, including deny-only Administrators in a filtered
    // admin token. Match numeric SIDs rather than localized account names.
    let groups = std::process::Command::new("whoami.exe")
        .args(["/groups", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    assert!(groups.status.success());
    let groups = String::from_utf8_lossy(&groups.stdout);
    assert!(
        groups.contains("\"S-1-16-8192\""),
        "expected medium integrity"
    );
    assert!(
        !groups.contains("\"S-1-5-32-544\""),
        "Administrators group present"
    );
    eprintln!("TokenIsElevated=0 integrity=medium Administrators=absent");
    native_junction_batch_and_foreign_replacements();
}

#[test]
fn native_junction_batch_and_foreign_replacements() {
    let root = tempfile::tempdir().unwrap();
    assert_ntfs(root.path());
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
    // Leave the fixture junction in place without a live DELETE handle: a
    // sharing violation must not mask the parent-reparse check below.
    drop(prepare(&repo, &wt, &["nested"]).unwrap());
    assert!(prepare(&repo, &wt, &["node_modules", "nested"]).is_err());
    assert!(!wt.join("node_modules").exists());
    // The source exists in a different repo, but the destination leaf is
    // missing on both sides of the junction. Only its parent is disallowed.
    let other = root.path().join("other");
    fs::create_dir_all(other.join("nested/new")).unwrap();
    let err = prepare(&other, &wt, &["nested/new"]).unwrap_err();
    assert!(err.to_string().contains("ordinary directory"), "{err}");
    assert!(!repo.join("nested/new").exists());
    fs::remove_dir_all(other.join("nested")).unwrap();
    assert!(prepare(&wt, &other, &["nested"]).is_err());
    fs::remove_dir(wt.join("nested")).unwrap();

    let inside = wt.join("Source");
    fs::create_dir_all(inside.join("source/cache")).unwrap();
    let err = prepare(&inside, &wt, &["source/cache"]).unwrap_err();
    assert!(
        err.to_string()
            .contains("destination is inside the source repo"),
        "{err}"
    );
    assert!(!inside.join("cache").exists());

    for name in ["straße", "strasse"] {
        fs::create_dir(repo.join(name)).unwrap();
        fs::write(repo.join(name).join("name"), name).unwrap();
    }
    let mut distinct = prepare(&repo, &wt, &["straße", "strasse"]).unwrap();
    for name in ["straße", "strasse"] {
        assert_eq!(
            fs::read_to_string(wt.join(name).join("name")).unwrap(),
            name
        );
    }
    distinct.cleanup().unwrap();
    let err = prepare(&repo, &wt, &["strasse", "STRASSE"]).unwrap_err();
    assert!(
        err.to_string().contains("duplicate dependency path"),
        "{err}"
    );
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
