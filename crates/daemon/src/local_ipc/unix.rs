use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
use interprocess::os::unix::local_socket::ListenerOptionsExt;
use interprocess::os::unix::uds_local_socket::{Listener as SyncListener, tokio};
use rustix::fs::{Mode, OFlags, fcntl_setfl, open};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket};
use rustix::process::geteuid;

pub const DEFAULT_ENDPOINT: &str = "/tmp/agent-fleet.sock";
pub(super) type Stream = tokio::Stream;

pub(super) struct Listener {
    // Check/unlink while the original socket and the recovery lock still exist.
    _socket: OwnedSocket,
    pub(super) inner: tokio::Listener,
    _guard: File,
}

impl Listener {
    pub(super) fn bind(endpoint: &OsStr) -> io::Result<Self> {
        let path = Path::new(endpoint);
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unix socket path needs a file name",
            )
        })?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let directory = fs::canonicalize(parent.unwrap_or(Path::new(".")))?;
        let uid = geteuid().as_raw();
        require_trusted_directory(&directory, uid)?;
        let path = directory.join(name);

        let mut guard_name = name.to_os_string();
        guard_name.push(".lock");
        let mut guard = lock_endpoint(&directory.join(guard_name), uid)?;
        let listener = match bind_socket(&path) {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                if !reclaim_stale_socket(&path, &mut guard, uid)? {
                    return Err(error);
                }
                bind_socket(&path)?
            }
            result => result?,
        };
        let identity = socket_identity(&path, uid)?;
        let owned_socket = OwnedSocket {
            path,
            identity,
            uid,
        };
        guard.rewind()?;
        guard.set_len(0)?;
        writeln!(guard, "{identity}")?;
        guard.sync_data()?;
        let inner = tokio::Listener::try_from(listener)?;
        Ok(Self {
            _socket: owned_socket,
            inner,
            _guard: guard,
        })
    }
}

fn bind_socket(path: &Path) -> io::Result<SyncListener> {
    ListenerOptions::new()
        .name(path.as_os_str().to_fs_name::<GenericFilePath>()?)
        .mode(0o600)
        .reclaim_name(false)
        .create_sync_as::<SyncListener>()
}

fn require_trusted_directory(directory: &Path, uid: u32) -> io::Result<()> {
    let meta = fs::metadata(directory)?;
    let owner = meta.uid();
    let not_writable_by_others = meta.mode() & 0o022 == 0;
    let sticky = meta.mode() & 0o1000 != 0;
    if meta.is_dir() && (owner == uid || owner == 0) && (not_writable_by_others || sticky) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unix IPC needs a trusted private or sticky socket directory",
        ))
    }
}

fn lock_endpoint(path: &Path, uid: u32) -> io::Result<File> {
    // Never follow a symlink or block opening a pre-existing special file.
    let guard = File::from(open(
        path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let meta = guard.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unix IPC lock must be a private, owned regular file",
        ));
    }
    guard.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::AddrInUse,
            "Unix IPC endpoint is already locked",
        ),
        fs::TryLockError::Error(error) => error,
    })?;
    let current = fs::symlink_metadata(path)?;
    if (current.dev(), current.ino()) != (meta.dev(), meta.ino()) {
        return Err(io::Error::other(
            "Unix IPC lock was replaced during startup",
        ));
    }
    // Keep this file after shutdown; deleting it would allow callers to hold
    // locks on different files. It also records which socket this service owns.
    Ok(guard)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity(u64, u64, i64, i64);

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} {} {}", self.0, self.1, self.2, self.3)
    }
}

fn socket_identity(path: &Path, uid: u32) -> io::Result<Identity> {
    let meta = fs::symlink_metadata(path)?;
    if !is_owned_socket(&meta, uid) {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "Unix IPC endpoint is not an owned socket",
        ));
    }
    Ok(Identity(
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

fn is_owned_socket(meta: &Metadata, uid: u32) -> bool {
    meta.file_type().is_socket() && meta.uid() == uid
}

fn reclaim_stale_socket(path: &Path, guard: &mut File, uid: u32) -> io::Result<bool> {
    let identity = socket_identity(path, uid)?;
    let mut record = Vec::new();
    Read::by_ref(guard).take(128).read_to_end(&mut record)?;
    if record != format!("{identity}\n").as_bytes() {
        return Ok(false);
    }

    // A live server with a full backlog can make blocking connect hang. Do not
    // reclaim on anything but an explicit connection refusal for our own inode.
    let probe = socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    fcntl_setfd(&probe, FdFlags::CLOEXEC)?;
    fcntl_setfl(&probe, OFlags::NONBLOCK)?;
    let address = SocketAddrUnix::new(path)?;
    if connect(&probe, &address) != Err(Errno::CONNREFUSED)
        || socket_identity(path, uid)? != identity
    {
        return Ok(false);
    }
    fs::remove_file(path)?;
    Ok(true)
}

struct OwnedSocket {
    path: PathBuf,
    identity: Identity,
    uid: u32,
}

impl Drop for OwnedSocket {
    fn drop(&mut self) {
        if socket_identity(&self.path, self.uid).is_ok_and(|identity| identity == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
