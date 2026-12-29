use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use sha2::{Digest, Sha256};

// Keep an open handle so its filesystem identity cannot be reused.
pub(super) struct Directory(File);

fn nested_git() -> io::Error {
    io::Error::other("The checkout contains an unmanaged nested .git entry")
}

fn safe_components(path: &Path) -> io::Result<Vec<&OsStr>> {
    path.components()
        .map(|part| match part {
            Component::Normal(name)
                if !cfg!(windows) || !name.as_encoded_bytes().contains(&b':') =>
            {
                Ok(name)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Git status path",
            )),
        })
        .collect()
}

pub(super) fn index_path(bytes: &[u8]) -> io::Result<&Path> {
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(bytes)
    };
    #[cfg(windows)]
    let name = OsStr::new(std::str::from_utf8(bytes).map_err(io::Error::other)?);
    Ok(Path::new(name))
}

fn hash_file(file: &File, risks: &mut Sha256) -> io::Result<()> {
    let before = file.metadata()?;
    let mut content = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut input = file.take(before.len());
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        content.update(&buffer[..read]);
    }
    let after = file.metadata()?;
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(io::Error::other(
            "A working file changed while it was inspected",
        ));
    }
    risks.update(content.finalize());
    Ok(())
}

fn replaced() -> io::Error {
    io::Error::other("the verified directory was moved or replaced")
}

impl Directory {
    pub(super) fn open_optional(path: &Path) -> io::Result<Option<Self>> {
        match Self::open(path) {
            Ok(directory) => Ok(Some(directory)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn verify(&self, path: &Path) -> io::Result<()> {
        self.matches(&Self::open(path)?)
    }

    pub(super) fn matches(&self, other: &Self) -> io::Result<()> {
        if same_directory(&self.0, &other.0)? {
            Ok(())
        } else {
            Err(replaced())
        }
    }

    pub(super) fn occupies(checkout: &Path, directory: Option<&Self>, workspace: &Path) -> bool {
        let resolved_checkout = canonicalize_existing_prefix(checkout);
        let resolved_workspace = canonicalize_existing_prefix(workspace);
        if resolved_checkout
            .as_deref()
            .zip(resolved_workspace.as_deref())
            .is_some_and(|(checkout, workspace)| path_starts_with(workspace, checkout))
        {
            return true;
        }
        directory.is_some_and(|directory| {
            workspace
                .ancestors()
                .chain(
                    resolved_workspace
                        .as_deref()
                        .into_iter()
                        .flat_map(Path::ancestors),
                )
                .any(|ancestor| {
                    Self::open(ancestor).is_ok_and(|entry| directory.matches(&entry).is_ok())
                })
        })
    }

    pub(super) fn quarantine(&self, path: &Path, gitdir: &Path) -> io::Result<PathBuf> {
        let staging = crate::worktree_recovery::quarantine_directory(gitdir)?;
        let relocated = staging.join(path.file_name().expect("admin directory name"));
        if let Err(error) = self.relocate_verified(path, &relocated) {
            let _ = std::fs::remove_dir(&staging);
            return Err(error);
        }
        Ok(relocated)
    }
}

fn canonicalize_existing_prefix(path: &Path) -> Option<PathBuf> {
    let mut tail = Vec::new();
    for ancestor in path.ancestors() {
        if let Ok(mut resolved) = ancestor.canonicalize() {
            for component in tail.into_iter().rev() {
                match component {
                    Component::ParentDir => {
                        resolved.pop();
                    }
                    Component::CurDir => {}
                    component => resolved.push(component.as_os_str()),
                }
            }
            return Some(resolved);
        }
        tail.push(ancestor.components().next_back()?);
    }
    None
}

#[cfg(not(windows))]
fn path_starts_with(path: &Path, base: &Path) -> bool {
    path.starts_with(base)
}

#[cfg(windows)]
fn path_starts_with(path: &Path, base: &Path) -> bool {
    use crate::dependency_reuse::windows::same_path_component;

    let mut path = path.components();
    base.components().all(|base| {
        path.next().is_some_and(|part| {
            part == base || same_path_component(part.as_os_str(), base.as_os_str()).unwrap_or(false)
        })
    })
}

fn restore_error(relocated: &Path, error: io::Error, restored: io::Result<()>) -> io::Error {
    match restored {
        Ok(()) => error,
        Err(restore) if restore.kind() == io::ErrorKind::NotFound => error,
        Err(restore) => io::Error::other(format!(
            "{error}; entry preserved at {} because its original name could not be restored: {restore}",
            relocated.display()
        )),
    }
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn move_path(source: &Path, target: &Path) -> io::Result<()> {
    crate::worktree_recovery::require_absent(target, "relocation destination is occupied")?;
    std::fs::rename(source, target)
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
impl Directory {
    fn relocate_verified(&self, source: &Path, target: &Path) -> io::Result<()> {
        self.verify(source)?;
        move_path(source, target)?;
        self.verify(target)
            .map_err(|error| restore_error(target, error, move_path(target, source)))
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn move_entry(
    from: &Directory,
    old: &OsStr,
    to: &Directory,
    new: &OsStr,
) -> rustix::io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};
    renameat_with(&from.0, old, &to.0, new, RenameFlags::NOREPLACE)
}

#[cfg(unix)]
impl Directory {
    fn open(path: &Path) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags, open};
        Ok(Self(
            open(
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?
            .into(),
        ))
    }

    pub(super) fn remove(&self, path: &Path) -> io::Result<()> {
        use rustix::fs::{AtFlags, statat};
        let parent = Self::open(path.parent().expect("checkout parent"))?;
        let name = path.file_name().expect("checkout name");
        let expected = rustix::fs::fstat(&self.0)?;
        let verify = || {
            let current = statat(&parent.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if current.st_ino == expected.st_ino && current.st_dev == expected.st_dev {
                Ok(())
            } else {
                Err(replaced())
            }
        };
        verify()?;
        self.remove_checkout(path, &parent)
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    fn remove_checkout(&self, path: &Path, parent: &Self) -> io::Result<()> {
        // All destructive traversal is relative to the original directory handle.
        verify_mount(&parent.0, &self.0, &is_mount_root)?;
        walk_dir(&self.0, true, true, &is_mount_root)?;
        self.remove_empty_checkout(path, parent)
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    fn remove_empty_checkout(&self, path: &Path, parent: &Self) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let parent_path = path.parent().expect("checkout parent");
        // Keep any moved replacement available for recovery on error.
        let staging_path = tempfile::Builder::new()
            .prefix(".fleet-removal-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent_path)?
            .keep();
        let result = self.finalize_checkout_unlink(path, parent, &staging_path);
        result.and(std::fs::remove_dir(staging_path))
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    fn finalize_checkout_unlink(
        &self,
        path: &Path,
        parent: &Self,
        staging_path: &Path,
    ) -> io::Result<()> {
        let staging = Self::open(staging_path)?;
        parent.verify(path.parent().expect("checkout parent"))?;
        let name = path.file_name().expect("checkout name");
        let leaf = OsStr::new("checkout");
        let relocated = staging_path.join(leaf);
        move_entry(parent, name, &staging, leaf)?;
        self.verify(&relocated)
            .and_then(|()| self.unlink_checkout(&staging, leaf))
            .map_err(|error| {
                restore_error(
                    &relocated,
                    error,
                    move_entry(&staging, leaf, parent, name).map_err(Into::into),
                )
            })
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    fn unlink_checkout(&self, staging: &Self, leaf: &OsStr) -> io::Result<()> {
        use rustix::{
            fs::{AtFlags, unlinkat},
            io::Errno,
        };

        // Preserve the linked checkout pointer if the final unlink must be retried.
        let git = OsStr::new(".git");
        let saved_git = match move_entry(self, git, staging, git) {
            Ok(()) => true,
            Err(Errno::NOENT) => false,
            Err(error) => return Err(error.into()),
        };
        if let Err(error) = unlinkat(&staging.0, leaf, AtFlags::REMOVEDIR) {
            if saved_git {
                move_entry(staging, git, self, git)?;
            }
            return Err(error.into());
        }
        if saved_git {
            unlinkat(&staging.0, git, AtFlags::empty())?;
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    fn remove_checkout(&self, _path: &Path, _parent: &Self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform cannot isolate the final directory unlink",
        ))
    }
}

#[cfg(unix)]
fn same_directory(a: &std::fs::File, b: &std::fs::File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok(a.ino() == b.ino() && a.dev() == b.dev())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn open_child(parent: &File, name: impl rustix::path::Arg) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, openat};
    Ok(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
impl Directory {
    fn relocate_verified(&self, source: &Path, target: &Path) -> io::Result<()> {
        let from = Self::open(source.parent().expect("source parent"))?;
        let old = source.file_name().expect("source name");
        let to = Self::open(target.parent().expect("target parent"))?;
        let new = target.file_name().expect("target name");
        self.matches(&Self(open_child(&from.0, old)?))?;
        move_entry(&from, old, &to, new)?;
        open_child(&to.0, new)
            .and_then(|entry| self.matches(&Self(entry)))
            .map_err(|error| {
                restore_error(
                    target,
                    error,
                    move_entry(&to, new, &from, old).map_err(Into::into),
                )
            })
    }

    pub(super) fn scan_checkout(&self, path: &Path) -> io::Result<()> {
        let parent = Self::open(path.parent().expect("checkout parent"))?;
        verify_mount(&parent.0, &self.0, &is_mount_root)?;
        walk_dir(&self.0, true, false, &is_mount_root)
    }

    pub(super) fn hash_working_file(
        &self,
        _root: &Path,
        path: &Path,
        risks: &mut Sha256,
    ) -> io::Result<()> {
        use rustix::{
            fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, readlinkat, statat},
            io::Errno,
        };

        let components = safe_components(path)?;
        let (leaf, parents) = components
            .split_last()
            .ok_or_else(|| io::Error::other("empty Git status path"))?;
        let mut parent = self.0.try_clone()?;
        for name in parents {
            let child = match open_child(&parent, *name) {
                Ok(child) => child,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    risks.update(b"missing");
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            verify_mount(&parent, &child, &is_mount_root)?;
            parent = child;
        }
        let stat = match statat(&parent, *leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => {
                risks.update(b"missing");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        risks.update(stat.st_ino.to_le_bytes());
        risks.update(stat.st_dev.to_le_bytes());
        risks.update(stat.st_mode.to_le_bytes());
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => {
                let file = openat(
                    &parent,
                    *leaf,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                let opened = fstat(&file)?;
                if (stat.st_dev, stat.st_ino, stat.st_mode)
                    != (opened.st_dev, opened.st_ino, opened.st_mode)
                {
                    return Err(io::Error::other(
                        "A working file was replaced during inspection",
                    ));
                }
                let file = file.into();
                verify_mount(&parent, &file, &is_mount_root)?;
                hash_file(&file, risks)?;
            }
            FileType::Symlink => risks.update(Sha256::digest(
                readlinkat(&parent, *leaf, Vec::new())?.as_bytes(),
            )),
            _ => {}
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn verify_mount(
    parent: &std::fs::File,
    child: &std::fs::File,
    is_mount_root: &impl Fn(&std::fs::File, &std::fs::File) -> io::Result<bool>,
) -> io::Result<()> {
    if rustix::fs::fstat(parent)?.st_dev != rustix::fs::fstat(child)?.st_dev
        || is_mount_root(parent, child)?
    {
        return Err(io::Error::other(
            "a mount boundary was found; unmount it before retrying cleanup",
        ));
    }
    Ok(())
}

#[cfg(target_vendor = "apple")]
fn is_mount_root(_parent: &std::fs::File, _child: &std::fs::File) -> io::Result<bool> {
    Ok(false)
}

#[cfg(target_os = "linux")]
fn is_mount_root(parent: &std::fs::File, child: &std::fs::File) -> io::Result<bool> {
    use rustix::{
        fs::{AtFlags, StatxAttributes, StatxFlags, statx},
        io::Errno,
    };

    // Query the opened directory, even if its name changed after openat.
    match statx(
        child,
        c"",
        AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::empty(),
    ) {
        Ok(stat)
            if stat
                .stx_attributes_mask
                .contains(StatxAttributes::MOUNT_ROOT) =>
        {
            return Ok(stat.stx_attributes.contains(StatxAttributes::MOUNT_ROOT));
        }
        Ok(_) | Err(Errno::NOSYS) => {}
        Err(error) => return Err(error.into()),
    }
    proc_mount_boundary(parent, child)
}

#[cfg(target_os = "linux")]
fn proc_mount_boundary(parent: &std::fs::File, child: &std::fs::File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let mount_id = |dir: &std::fs::File| -> io::Result<u64> {
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
        info.lines()
            .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
            .ok_or_else(|| io::Error::other("could not verify the directory mount ID"))
    };
    let (parent_id, child_id) = (mount_id(parent)?, mount_id(child)?);
    if parent_id != child_id {
        return Ok(true);
    }
    // Compare numeric IDs so escaped paths and stacked bind mounts are handled.
    let mountinfo = std::fs::read("/proc/self/mountinfo")?;
    let child_id = child_id.to_string();
    if !mountinfo
        .split(|byte| *byte == b'\n')
        .any(|record| record.split(|byte| *byte == b' ').next() == Some(child_id.as_bytes()))
    {
        return Err(io::Error::other(
            "could not verify mount containment in mountinfo",
        ));
    }
    Ok(false)
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn walk_dir(
    dir: &File,
    checkout_root: bool,
    remove: bool,
    is_mount_root: &impl Fn(&std::fs::File, &std::fs::File) -> io::Result<bool>,
) -> io::Result<()> {
    use rustix::{
        fs::{AtFlags, Dir, FileType, statat, unlinkat},
        io::Errno,
    };

    if !checkout_root && remove {
        match statat(dir, c".git", AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(nested_git()),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }

    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        if name.to_bytes().eq_ignore_ascii_case(b".git") {
            if !checkout_root {
                return Err(nested_git());
            }
            if name == c".git" {
                continue;
            }
        }
        match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
                let child = open_child(dir, name)?;
                verify_mount(dir, &child, is_mount_root)?;
                walk_dir(&child, false, remove, is_mount_root)?;
                if remove {
                    unlinkat(dir, name, AtFlags::REMOVEDIR)?;
                }
            }
            Ok(_) if remove => unlinkat(dir, name, AtFlags::empty())?,
            Ok(_) => {}
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        }
    }

    Ok(())
}

#[cfg(windows)]
impl Directory {
    fn open(path: &Path) -> io::Result<Self> {
        use crate::dependency_reuse::windows::{SHARED, open_entry};
        use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
        Ok(Self(ordinary_handle(open_entry(
            path,
            FILE_READ_ATTRIBUTES,
            SHARED,
        )?)?))
    }

    pub(super) fn remove(&self, path: &Path) -> io::Result<()> {
        use crate::dependency_reuse::windows::lock_directory;
        let _parent = lock_directory(path.parent().expect("checkout parent"))?;
        let directory = Self(open_for_removal(path)?);
        self.matches(&directory)?;
        walk_dir(path, &directory.0, true, true)
    }

    pub(super) fn scan_checkout(&self, path: &Path) -> io::Result<()> {
        use crate::dependency_reuse::windows::lock_directory;
        let directory = Self(lock_directory(path)?);
        self.matches(&directory)?;
        walk_dir(path, &directory.0, true, false)
    }

    pub(super) fn hash_working_file(
        &self,
        root: &Path,
        path: &Path,
        risks: &mut Sha256,
    ) -> io::Result<()> {
        use crate::dependency_reuse::windows::{
            SHARED, identity, lock_directory, open_entry, reparse,
        };
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::{
            Foundation::GENERIC_READ, Storage::FileSystem::FILE_READ_ATTRIBUTES,
        };

        let components = safe_components(path)?;
        let (leaf, parents) = components
            .split_last()
            .ok_or_else(|| io::Error::other("empty Git status path"))?;
        let root_lock = Self(lock_directory(root)?);
        self.matches(&root_lock)?;
        let mut ancestors = vec![root_lock.0];
        let mut resolved = root.to_owned();
        for name in parents {
            resolved.push(name);
            let entry = match open_entry(&resolved, FILE_READ_ATTRIBUTES, SHARED) {
                Ok(entry) => entry,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    risks.update(b"missing");
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            if reparse(&entry.metadata()?) {
                return hash_reparse(&entry, &resolved, risks);
            }
            let locked = lock_directory(&resolved)?;
            if !same_directory(&entry, &locked)? {
                return Err(replaced());
            }
            ancestors.push(locked);
        }
        resolved.push(leaf);
        let entry = match open_entry(&resolved, FILE_READ_ATTRIBUTES, SHARED) {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                risks.update(b"missing");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let metadata = entry.metadata()?;
        if reparse(&metadata) {
            return hash_reparse(&entry, &resolved, risks);
        }
        risks.update(format!("{:?}", identity(&entry)?).as_bytes());
        risks.update(metadata.file_attributes().to_le_bytes());
        if metadata.is_file() {
            let file = open_entry(&resolved, GENERIC_READ, SHARED)?;
            if !same_directory(&entry, &file)? || reparse(&file.metadata()?) {
                return Err(replaced());
            }
            hash_file(&file, risks)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
fn hash_reparse(entry: &File, path: &Path, risks: &mut Sha256) -> io::Result<()> {
    use crate::dependency_reuse::windows::identity;
    use std::os::windows::fs::MetadataExt;

    risks.update(format!("{:?}", identity(entry)?).as_bytes());
    let metadata = entry.metadata()?;
    risks.update(metadata.file_attributes().to_le_bytes());
    risks.update(metadata.last_write_time().to_le_bytes());
    if let Ok(target) = std::fs::read_link(path) {
        risks.update(Sha256::digest(target.as_os_str().as_encoded_bytes()));
    }
    Ok(())
}

#[cfg(windows)]
fn same_directory(a: &std::fs::File, b: &std::fs::File) -> io::Result<bool> {
    use crate::dependency_reuse::windows::identity;
    Ok(identity(a)? == identity(b)?)
}

#[cfg(windows)]
fn ordinary_handle(file: std::fs::File) -> io::Result<std::fs::File> {
    let metadata = file.metadata()?;
    if !metadata.is_dir() || crate::dependency_reuse::windows::reparse(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an ordinary managed directory",
        ));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_for_removal(path: &Path) -> io::Result<std::fs::File> {
    use crate::dependency_reuse::windows::open_entry;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
    };
    ordinary_handle(open_entry(
        path,
        DELETE | FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )?)
}

#[cfg(windows)]
fn walk_dir(path: &Path, directory: &File, checkout_root: bool, remove: bool) -> io::Result<()> {
    use crate::dependency_reuse::windows::{delete_entry, lock_directory, reparse};
    use std::{fs, os::windows::fs::MetadataExt};
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

    if !checkout_root && remove {
        match path.join(".git").symlink_metadata() {
            Ok(_) => return Err(nested_git()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    // The deletion handle denies rename and delete sharing for this ancestor.
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name().eq_ignore_ascii_case(".git") {
            if checkout_root {
                continue;
            }
            return Err(nested_git());
        }
        let path = entry.path();
        let metadata = path.symlink_metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            if !reparse(&metadata) {
                let child = if remove {
                    open_for_removal(&path)?
                } else {
                    lock_directory(&path)?
                };
                walk_dir(&path, &child, false, remove)?;
            } else if remove {
                fs::remove_dir(path)?;
            }
        } else if remove {
            remove_file(&path)?;
        }
    }
    if !remove {
        return Ok(());
    }
    if checkout_root {
        match remove_file(&path.join(".git")) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    delete_entry(directory)
}

#[cfg(windows)]
fn remove_file(path: &Path) -> io::Result<()> {
    use crate::dependency_reuse::windows::{open_entry, reparse};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        FILE_DISPOSITION_INFO_EX, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileDispositionInfoEx, SetFileInformationByHandle,
    };

    match std::fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
        result => return result,
    }
    let file = open_entry(
        path,
        DELETE | FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || reparse(&metadata) || !metadata.permissions().readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Delete a read-only entry without changing attributes on other hard links.
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    let result = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle().cast(),
            FileDispositionInfoEx,
            (&raw const disposition).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn tc_111_07_missing_descendant_paths_use_component_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("Checkout");
    let descendant = checkout.join("missing/../packages/./app");
    assert!(Directory::occupies(&checkout, None, &descendant));
    assert!(!Directory::occupies(
        &checkout,
        None,
        &temp.path().join("Checkout-backup/packages/app")
    ));
    #[cfg(windows)]
    assert!(Directory::occupies(
        &checkout,
        None,
        &temp.path().join("cHECKOUT/Packages/App")
    ));
}

#[cfg(all(test, unix))]
#[test]
fn tc_111_07_workspace_alias_resolves_inside_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("checkout");
    let packages = checkout.join("packages");
    std::fs::create_dir_all(&packages).unwrap();
    let alias = temp.path().join("workspace-alias");
    std::os::unix::fs::symlink(&packages, &alias).unwrap();
    let directory = Directory::open(&checkout).unwrap();
    assert!(Directory::occupies(
        &checkout,
        Some(&directory),
        &alias.join("app/missing")
    ));
}

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
#[test]
fn tc_111_06_final_unlink_restores_a_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let parent = Directory::open(temp.path()).unwrap();
    let original = Directory::open(&checkout).unwrap();
    std::fs::rename(&checkout, temp.path().join("moved")).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    let replacement = Directory::open(&checkout).unwrap();

    assert!(original.remove_empty_checkout(&checkout, &parent).is_err());
    replacement.verify(&checkout).unwrap();
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn tc_111_08_mount_boundary_preserves_external_sentinel() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("checkout");
    // Stand in for an opened bind mount without needing mount privileges.
    let external = checkout.join("nested/shared");
    std::fs::create_dir_all(&external).unwrap();
    let sentinel = external.join("sentinel");
    std::fs::write(&sentinel, "shared content").unwrap();
    let root = Directory::open(&checkout).unwrap();
    let boundary = Directory::open(&external).unwrap();

    let result = walk_dir(&root.0, true, true, &|_, child| {
        same_directory(&boundary.0, child)
    });
    assert!(result.unwrap_err().to_string().contains("mount boundary"));
    assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "shared content");
}
