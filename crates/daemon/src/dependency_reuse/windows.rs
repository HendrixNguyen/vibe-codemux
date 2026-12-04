//! NTFS junctions for existing worktrees. All handles used to operate on a
//! junction itself are opened without following its reparse point.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    FILE_INFO_BY_HANDLE_CLASS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileAttributeTagInfo, FileDispositionInfo, FileIdInfo,
    GetFileInformationByHandleEx, SetFileInformationByHandle,
};
use windows_sys::Win32::System::{
    IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT, SystemServices::IO_REPARSE_TAG_MOUNT_POINT,
};

use super::{at_path, invalid, mount_point::mount_point};

const SHARED: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Identity(u64, [u8; 16]);

#[derive(Debug)]
pub(super) struct LinkPlan {
    relative: PathBuf,
    destination: PathBuf,
    reparse_data: Vec<u8>,
    parent: Identity,
    // Keep every ancestor open without delete-sharing through creation.
    _parents: Vec<File>,
}

#[derive(Debug)]
pub(super) struct OwnedLink {
    relative: PathBuf,
    parent: Identity,
    // Keep the original file object alive so identity cannot be reused.
    entry: File,
}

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
            _parents: parents,
        })
    }

    pub(super) fn create(self) -> io::Result<OwnedLink> {
        // A late occupant is never opened with mutation rights.
        fs::create_dir(&self.destination).map_err(|error| at_path(&self.destination, error))?;
        let entry = match open_entry(
            &self.destination,
            GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE,
            SHARED,
        ) {
            Ok(entry) => entry,
            Err(error) => {
                // We have no handle to prove what is now at this path.
                return Err(at_path(
                    &self.destination,
                    io::Error::new(
                        error.kind(),
                        format!(
                            "{error}; newly created directory could not be opened to roll back"
                        ),
                    ),
                ));
            }
        };
        if reparse(&entry.metadata()?) {
            return Err(invalid(
                &self.destination,
                "new junction directory was replaced during preparation",
            ));
        }
        if let Err(error) = set_junction(&entry, &self.reparse_data) {
            let error = match delete_entry(&entry) {
                Ok(()) => error,
                Err(rollback) => io::Error::new(
                    error.kind(),
                    format!("{error}; junction rollback failed: {rollback}"),
                ),
            };
            return Err(at_path(&self.destination, error));
        }
        Ok(OwnedLink {
            relative: self.relative,
            parent: self.parent,
            entry,
        })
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
        if identity(&candidate)? != identity(&self.entry)?
            || tag(&candidate)? != IO_REPARSE_TAG_MOUNT_POINT
        {
            return Ok(());
        }
        // FileDispositionInfo operates on this opened object, never the target
        // or a replacement at the same pathname. The caller serializes renames
        // of the worktree/junction with cleanup.
        delete_entry(&self.entry).map_err(|error| at_path(&destination, error))
    }
}

pub(super) fn reparse(metadata: &Metadata) -> bool {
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

fn lock_directory(path: &Path) -> io::Result<File> {
    let directory = open_entry(
        path,
        FILE_READ_ATTRIBUTES,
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

fn open_entry(path: &Path, access: u32, share: u32) -> io::Result<File> {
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

fn identity(entry: &File) -> io::Result<Identity> {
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

fn delete_entry(entry: &File) -> io::Result<()> {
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

fn checked(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
