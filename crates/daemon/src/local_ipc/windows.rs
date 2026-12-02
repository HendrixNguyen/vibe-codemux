use std::ffi::OsStr;
use std::io;

use interprocess::os::windows::named_pipe::{
    PipeListenerOptions,
    pipe_mode::Bytes,
    tokio::{PipeListener, PipeStream},
};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use widestring::u16cstr;

pub const DEFAULT_ENDPOINT: &str = r"\\.\pipe\agent-fleet";
pub(super) type Stream = PipeStream<Bytes, Bytes>;

pub(super) struct Listener {
    pub(super) inner: PipeListener<Bytes, Bytes>,
}

impl Listener {
    pub(super) fn bind(endpoint: &OsStr) -> io::Result<Self> {
        let path = endpoint
            .to_str()
            .filter(|path| {
                path.strip_prefix(r"\\.\pipe\")
                    .is_some_and(|name| !name.is_empty() && !name.contains(['\\', '/', '\0']))
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected a local named pipe path",
                )
            })?;

        // The protected DACL grants access to the Windows pipe owner.
        let descriptor = SecurityDescriptor::deserialize(u16cstr!("D:P(A;;GA;;;OW)"))?;
        let inner = PipeListenerOptions::new()
            .path(path)
            .accept_remote(false)
            .security_descriptor(Some(descriptor))
            .create_tokio_duplex::<Bytes>()?;
        Ok(Self { inner })
    }
}
