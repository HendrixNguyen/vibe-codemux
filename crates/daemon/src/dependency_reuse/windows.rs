//! NTFS junctions for existing worktrees. All handles used to operate on a
//! junction itself are opened without following its reparse point.

use std::ffi::OsStr;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Wdk::{
    Foundation::OBJECT_ATTRIBUTES,
    Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
        NtCreateFile,
    },
};
use windows_sys::Win32::Foundation::{
    GENERIC_WRITE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    FILE_INFO_BY_HANDLE_CLASS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TRAVERSE, FileAttributeTagInfo, FileDispositionInfo, FileIdInfo,
    GetFileInformationByHandleEx, SYNCHRONIZE, SetFileInformationByHandle,
};
use windows_sys::Win32::System::{
    IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT, SystemServices::IO_REPARSE_TAG_MOUNT_POINT,
};

use super::{at_path, invalid, mount_point::mount_point};

pub(crate) const SHARED: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Identity(u64, [u8; 16]);

#[derive(Debug)]
pub(super) struct LinkPlan {
    relative: PathBuf,
    destination: PathBuf,
    reparse_data: Vec<u8>,
    parent: Identity,
    // Keep every ancestor open without delete-sharing through creation.
    parents: Vec<File>,
}

#[derive(Debug)]
pub(super) struct OwnedLink {
    relative: PathBuf,
    parent: Identity,
    // Keep the original file object alive so identity cannot be reused.
    entry: File,
    expected_tag: u32,
}

type CreateResult = Result<OwnedLink, (io::Error, Option<OwnedLink>)>;

impl LinkPlan {
    pub(super) fn new(worktree: &Path, relative: &Path, target: PathBuf) -> io::Result<Self> {
        let destination = worktree.join(relative);
        let (parents, parent) = lock_parents(worktree, relative)?;
        match destination.symlink_metadata() {
            Ok(_) => return Err(at_path(&destination, io::ErrorKind::AlreadyExists.into())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(at_path(&destination, error)),
        }
        let target: Vec<_> = target.as_os_str().encode_wide().collect();
        Ok(Self {
            relative: relative.to_owned(),
            destination,
            reparse_data: mount_point(&target)?,
            parent,
            parents,
        })
    }

    pub(super) fn validate_destination(&self, source: &Path, prior: &[Self]) -> io::Result<()> {
        let source_id = identity(&open_entry(source, FILE_READ_ATTRIBUTES, SHARED)?)?;
        for ancestor in &self.parents {
            if identity(ancestor)? == source_id {
                return Err(invalid(
                    &self.destination,
                    "destination is inside the source repo",
                ));
            }
        }
        for other in prior {
            if self.parent == other.parent && same_path_component(self.leaf(), other.leaf())? {
                return Err(invalid(&self.destination, "duplicate dependency path"));
            }
        }
        Ok(())
    }

    fn leaf(&self) -> &OsStr {
        self.relative.file_name().unwrap()
    }

    pub(super) fn create(self) -> CreateResult {
        self.create_with(set_junction)
    }

    fn create_with(self, set: impl FnOnce(&File, &[u8]) -> io::Result<()>) -> CreateResult {
        let entry = create_directory(self.parents.last().unwrap(), self.leaf())
            .map_err(|error| (at_path(&self.destination, error), None))?;
        let result = set(&entry, &self.reparse_data);
        let link = OwnedLink {
            relative: self.relative,
            parent: self.parent,
            entry,
            // A failed set leaves an ordinary directory, not a junction.
            expected_tag: if result.is_ok() {
                IO_REPARSE_TAG_MOUNT_POINT
            } else {
                0
            },
        };
        match result {
            Ok(()) => Ok(link),
            Err(error) => Err((at_path(&self.destination, error), Some(link))),
        }
    }
}

impl OwnedLink {
    pub(super) fn remove(&self, worktree: &Path) -> io::Result<()> {
        let destination = worktree.join(&self.relative);
        let (_parents, parent) = match lock_parents(worktree, &self.relative) {
            Ok(locks) => locks,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if parent != self.parent {
            return Ok(());
        }
        // Resolve the current pathname without following it and compare its
        // identity to our retained handle. Share DELETE because the owned
        // handle already requested it.
        let candidate = match open_entry(&destination, FILE_READ_ATTRIBUTES, SHARED) {
            Ok(candidate) => candidate,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(at_path(&destination, error)),
        };
        if identity(&candidate)? != identity(&self.entry)? || tag(&candidate)? != self.expected_tag
        {
            return Ok(());
        }
        // FileDispositionInfo operates on this opened object, never the target
        // or a replacement at the same pathname. The caller serializes renames
        // of the worktree/junction with cleanup.
        delete_entry(&self.entry).map_err(|error| at_path(&destination, error))
    }
}

pub(crate) fn reparse(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(super) fn safe_component(part: &OsStr) -> bool {
    let name = part.to_string_lossy();
    if name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(*prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn lock_parents(worktree: &Path, relative: &Path) -> io::Result<(Vec<File>, Identity)> {
    let mut path = worktree.to_owned();
    let mut locks = vec![lock_directory(&path)?];
    for component in relative.parent().unwrap().components() {
        path.push(component.as_os_str());
        locks.push(lock_directory(&path)?);
    }
    let id = identity(locks.last().unwrap())?;
    Ok((locks, id))
}

pub(crate) fn lock_directory(path: &Path) -> io::Result<File> {
    let directory = open_entry(
        path,
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )
    .map_err(|error| at_path(path, error))?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || reparse(&metadata) {
        return Err(invalid(
            path,
            "junction parent must be an ordinary directory",
        ));
    }
    Ok(directory)
}

// Ordinal comparison on the original UTF-16 units: no lossy conversion or
// multi-character expansions. Conservatively reject case-only duplicates even
// in a case-sensitive destination parent.
pub(crate) fn same_path_component(left: &OsStr, right: &OsStr) -> io::Result<bool> {
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    // SAFETY: both slices contain exactly the specified number of UTF-16 units
    // (preflighted single filesystem components).
    let order = unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        )
    };
    checked(order)?;
    Ok(order == CSTR_EQUAL)
}

// CreateDirectoryW doesn't return a handle. FILE_CREATE returns a handle to
// the new directory or fails if the leaf is occupied; never reopen by name.
fn create_directory(parent: &File, leaf: &OsStr) -> io::Result<File> {
    let mut units: Vec<_> = leaf.encode_wide().collect();
    let len = u16::try_from(size_of_val(units.as_slice()))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "junction name too long"))?;
    let name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: units.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut handle = ptr::null_mut();
    // SAFETY: parent, counted name and out-parameters live through this
    // synchronous call. No optional allocation or extended attributes.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE | SYNCHRONIZE,
            &attributes,
            &mut Default::default(),
            ptr::null(),
            0,
            SHARED,
            FILE_CREATE,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        // SAFETY: pure translation of the returned NTSTATUS.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    // SAFETY: FILE_CREATE succeeded and transferred this handle to us.
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub(crate) fn open_entry(path: &Path, access: u32, share: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn query<T>(entry: &File, class: FILE_INFO_BY_HANDLE_CLASS, info: &mut T) -> io::Result<()> {
    // SAFETY: the live File owns the handle, and the struct is sized for its
    // respective Windows information class and writable for the whole call.
    let result = unsafe {
        GetFileInformationByHandleEx(
            entry.as_raw_handle(),
            class,
            ptr::from_mut(info).cast(),
            size_of::<T>() as u32,
        )
    };
    checked(result)
}

pub(crate) fn identity(entry: &File) -> io::Result<Identity> {
    let mut info = FILE_ID_INFO::default();
    query(entry, FileIdInfo, &mut info)?;
    Ok(Identity(info.VolumeSerialNumber, info.FileId.Identifier))
}

fn tag(entry: &File) -> io::Result<u32> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    query(entry, FileAttributeTagInfo, &mut info)?;
    Ok(info.ReparseTag)
}

fn set_junction(entry: &File, bytes: &[u8]) -> io::Result<()> {
    let mut returned = 0;
    // SAFETY: synchronous call with a valid no-follow handle and an initialized
    // mount-point buffer of exactly the specified length.
    let result = unsafe {
        DeviceIoControl(
            entry.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            bytes.as_ptr().cast(),
            bytes.len() as u32,
            ptr::null_mut(),
            0,
            &mut returned,
            ptr::null_mut(),
        )
    };
    checked(result)
}

pub(crate) fn delete_entry(entry: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: Windows reads this record from the initialized struct; entry is
    // the original live, no-follow handle opened with DELETE access.
    let result = unsafe {
        SetFileInformationByHandle(
            entry.as_raw_handle(),
            FileDispositionInfo,
            ptr::from_ref(&info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    checked(result)
}

#[cfg(test)]
fn install_fixture(
    path: &Path,
    plan: LinkPlan,
    set: impl FnOnce(&File, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut reuse = crate::dependency_reuse::DependencyReuse {
        worktree: path.to_owned(),
        cargo_target: path.join("unused"),
        owned: Vec::new(),
    };
    match plan.create_with(set) {
        Ok(_) => panic!("expected a fixture setup failure"),
        Err((setup, incomplete)) => Err(reuse.failed_install(setup, incomplete)),
    }
}

#[cfg(test)]
#[test]
fn setup_failure_removes_the_owned_empty_directory() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().canonicalize().unwrap();
    let plan = LinkPlan::new(&path, Path::new("leaf"), path.clone()).unwrap();
    let err = install_fixture(&path, plan, |entry, _| {
        assert_eq!(
            identity(entry)?,
            identity(&open_entry(
                &path.join("leaf"),
                FILE_READ_ATTRIBUTES,
                SHARED
            )?)?
        );
        Err(io::Error::other("fixture setup failure"))
    })
    .unwrap_err();
    assert!(err.to_string().ends_with("fixture setup failure"), "{err}");
    assert_eq!(
        path.join("leaf").symlink_metadata().unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[cfg(test)]
#[test]
fn failed_rollback_can_be_retried_without_deleting_a_replacement() {
    for replace in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let leaf = path.join("leaf");
        let sentinel = leaf.join("sentinel");
        let plan = LinkPlan::new(&path, Path::new("leaf"), path.clone()).unwrap();
        let mut err = install_fixture(&path, plan, |_, _| {
            std::fs::write(&sentinel, b"keep")?;
            Err(io::Error::other("fixture setup failure"))
        })
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("fixture setup failure; rollback also failed:"),
            "{err}"
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
        let rollback = err
            .get_mut()
            .unwrap()
            .downcast_mut::<super::PrepareRollbackError>()
            .unwrap();
        assert!(rollback.retry_cleanup().is_err());
        if replace {
            std::fs::rename(&leaf, path.join("moved")).unwrap();
            std::fs::create_dir(&leaf).unwrap();
        } else {
            std::fs::remove_file(&sentinel).unwrap();
        }
        rollback.retry_cleanup().unwrap();
        rollback.retry_cleanup().unwrap();
        assert_eq!(leaf.exists(), replace);
        if replace {
            assert_eq!(std::fs::read(path.join("moved/sentinel")).unwrap(), b"keep");
        }
    }
}

fn checked(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
