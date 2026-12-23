//! One-shot framed commands shared by desktop actions.

use std::{
    ffi::{OsStr, OsString},
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, MAX_CONTROL_EVENT_BYTES,
    MAX_CONTROL_REQUEST_BYTES, PROTOCOL_VERSION, ServerEvent,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::oneshot,
    time::timeout,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CommandError {
    InvalidRequest,
    ConnectFailed,
    ReplyLost,
}

pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn send_command(
    endpoint: &OsStr,
    request: ClientRequest,
    deadline: Duration,
) -> Result<ControlReply, CommandError> {
    let mut bytes = serde_json::to_vec(&ControlMessage::new(request))
        .map_err(|_| CommandError::InvalidRequest)?;
    if bytes.len() > MAX_CONTROL_REQUEST_BYTES {
        return Err(CommandError::InvalidRequest);
    }
    bytes.push(b'\n');

    let mut stream = timeout(deadline, crate::ipc::connect(endpoint))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(CommandError::ConnectFailed)?;

    timeout(deadline, async {
        stream.write_all(&bytes).await.ok()?;
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            (&mut reader)
                .take(MAX_CONTROL_EVENT_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)
                .await
                .ok()?;
            if line.pop() != Some(b'\n') {
                return None;
            }
            let frame: serde_json::Value = serde_json::from_slice(&line).ok()?;
            if frame["protocol_version"] != PROTOCOL_VERSION {
                return None;
            }
            if frame.get("response").is_some() {
                return serde_json::from_value::<ControlMessage<ControlReply>>(frame).ok();
            }
            serde_json::from_value::<ControlMessage<ServerEvent>>(frame).ok()?;
        }
    })
    .await
    .ok()
    .flatten()
    .map(|message| message.payload)
    .ok_or(CommandError::ReplyLost)
}

pub(crate) async fn send_command_from_ui(
    endpoint: OsString,
    request: ClientRequest,
) -> Result<ControlReply, CommandError> {
    let (reply, receive) = oneshot::channel();
    std::thread::Builder::new()
        .name("fleet-ui-command".into())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .map_err(|_| CommandError::ConnectFailed)
                .and_then(|runtime| {
                    runtime.block_on(send_command(&endpoint, request, COMMAND_TIMEOUT))
                });
            let _ = reply.send(result);
        })
        .map_err(|_| CommandError::ConnectFailed)?;
    receive.await.unwrap_or(Err(CommandError::ReplyLost))
}
