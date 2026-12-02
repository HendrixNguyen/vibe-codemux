use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
use interprocess::os::unix::local_socket::ListenerOptionsExt;
use interprocess::os::unix::uds_local_socket::{Listener as SyncListener, tokio};

pub const DEFAULT_ENDPOINT: &str = "/tmp/agent-fleet.sock";
pub(super) type Stream = tokio::Stream;

pub(super) struct Listener {
    // Check the path while the listener still holds the original socket inode.
    _socket: OwnedSocket,
    pub(super) inner: tokio::Listener,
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
        let path = fs::canonicalize(parent.unwrap_or(Path::new(".")))?.join(name);
        let listener = ListenerOptions::new()
            .name(path.as_os_str().to_fs_name::<GenericFilePath>()?)
            .mode(0o600)
            .reclaim_name(false)
            .create_sync_as::<SyncListener>()?;
        let identity = socket_identity(&path)?;
        let socket = OwnedSocket { path, identity };
        let inner = tokio::Listener::try_from(listener)?;
        Ok(Self {
            _socket: socket,
            inner,
        })
    }
}

struct OwnedSocket {
    path: PathBuf,
    identity: (u64, u64),
}

fn socket_identity(path: &Path) -> io::Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_socket() {
        return Err(io::Error::other("IPC endpoint is no longer a socket"));
    }
    Ok((metadata.dev(), metadata.ino()))
}

impl Drop for OwnedSocket {
    fn drop(&mut self) {
        if socket_identity(&self.path).is_ok_and(|identity| identity == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
