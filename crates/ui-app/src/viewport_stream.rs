use std::{
    ffi::{OsStr, OsString},
    io,
    thread::{self, JoinHandle},
    time::Duration,
};

use core_protocol::{ViewportCodec, Vt100Snapshot};
use dioxus::prelude::*;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::{oneshot, watch},
    time::timeout,
};

use crate::ipc;
use crate::worker_cleanup::join_worker_bounded;

const HANDSHAKE_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

pub fn viewport_endpoint(control_endpoint: &OsStr) -> OsString {
    let mut endpoint = control_endpoint.to_os_string();
    endpoint.push(".viewport");
    endpoint
}

pub fn is_valid_ticket_id(ticket_id: &str) -> bool {
    (1..=128).contains(&ticket_id.len()) && !ticket_id.chars().any(char::is_control)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ViewportStreamStatus {
    #[default]
    Idle,
    Connecting,
    Live,
    Closed,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewportStreamFrame {
    pub status: ViewportStreamStatus,
    pub snapshot: Option<Vt100Snapshot>,
}

#[derive(Clone, Copy, PartialEq)]
pub struct ViewportStreamState {
    pub snapshot: ReadSignal<Option<Vt100Snapshot>>,
    pub status: ReadSignal<ViewportStreamStatus>,
}

pub async fn read_viewport_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    codec: &ViewportCodec,
    payload_buf: &mut Vec<u8>,
) -> io::Result<Option<Vt100Snapshot>> {
    let mut prefix = [0; ViewportCodec::PREFIX_LEN];
    let mut remaining = prefix.as_mut_slice();
    while !remaining.is_empty() {
        let count = reader.read(remaining).await?;
        if count == 0 {
            if remaining.len() == ViewportCodec::PREFIX_LEN {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated viewport frame",
            ));
        }
        remaining = &mut remaining[count..];
    }

    let header = codec.decode_header(prefix)?;
    payload_buf.clear();
    reader
        .take(header.payload_len as u64)
        .read_to_end(payload_buf)
        .await?;
    codec.decode_payload(header, payload_buf).map(Some)
}

pub struct ViewportSubscription {
    cancel: Option<oneshot::Sender<()>>,
    receiver: Option<watch::Receiver<ViewportStreamFrame>>,
    worker: Option<JoinHandle<()>>,
}

impl ViewportSubscription {
    pub fn connect(control_endpoint: OsString, ticket_id: String) -> io::Result<Self> {
        if !is_valid_ticket_id(&ticket_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid ticket ID",
            ));
        }

        let endpoint = viewport_endpoint(&control_endpoint);
        let (cancel, cancelled) = oneshot::channel();
        let (updates, receiver) = watch::channel(ViewportStreamFrame {
            status: ViewportStreamStatus::Connecting,
            snapshot: None,
        });
        // Keep runtime creation and teardown on the worker thread.
        let worker = thread::Builder::new()
            .name("fleet-ui-viewport".into())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            tokio::select! {
                                biased;
                                _ = cancelled => Ok(()),
                                () = updates.closed() => Ok(()),
                                result = stream_viewport(&endpoint, &ticket_id, &updates) => result,
                            }
                        })
                    });
                let status = match result {
                    Ok(()) => ViewportStreamStatus::Closed,
                    Err(error) => ViewportStreamStatus::Error(error.to_string()),
                };
                updates.send_modify(|frame| frame.status = status);
            })?;

        Ok(Self {
            cancel: Some(cancel),
            receiver: Some(receiver),
            worker: Some(worker),
        })
    }

    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.receiver.as_mut().unwrap().changed().await
    }

    pub fn borrow_and_update(&mut self) -> watch::Ref<'_, ViewportStreamFrame> {
        self.receiver.as_mut().unwrap().borrow_and_update()
    }
}

impl Drop for ViewportSubscription {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        drop(self.receiver.take());
        if let Some(worker) = self.worker.take() {
            join_worker_bounded(worker, "fleet-ui-viewport-cleanup");
        }
    }
}

async fn stream_viewport(
    endpoint: &OsStr,
    ticket_id: &str,
    updates: &watch::Sender<ViewportStreamFrame>,
) -> io::Result<()> {
    let stream = ipc::connect(endpoint).await?;
    let (mut reader, mut writer) = tokio::io::split(stream);
    timeout(HANDSHAKE_WRITE_TIMEOUT, async {
        writer
            .write_all(format!("{ticket_id}\n").as_bytes())
            .await?;
        writer.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "viewport handshake timed out"))??;
    // The daemon treats either write-side EOF or any byte after LF as cancellation.
    let _writer = writer;
    let codec = ViewportCodec::default();
    let mut payload = Vec::new();
    while let Some(snapshot) = read_viewport_frame(&mut reader, &codec, &mut payload).await? {
        updates.send_replace(ViewportStreamFrame {
            status: ViewportStreamStatus::Live,
            snapshot: Some(snapshot),
        });
    }
    Ok(())
}

type ViewportTarget = (String, u64);
type TaggedFrame = (ViewportTarget, ViewportStreamFrame);

async fn forward_viewport(
    endpoint: OsString,
    target: ViewportTarget,
    mut latest: Signal<Option<TaggedFrame>>,
) {
    match ViewportSubscription::connect(endpoint, target.0.clone()) {
        Ok(mut subscription) => {
            while subscription.changed().await.is_ok() {
                let frame = subscription.borrow_and_update().clone();
                latest.set(Some((target.clone(), frame)));
            }
        }
        Err(error) => latest.set(Some((
            target,
            ViewportStreamFrame {
                status: ViewportStreamStatus::Error(error.to_string()),
                snapshot: None,
            },
        ))),
    }
}

/// Follow the inspected ticket on the current control connection.
pub fn use_viewport_stream(
    endpoint: OsString,
    ticket_id: ReadSignal<Option<String>>,
    daemon_connected: ReadSignal<bool>,
    connection_generation: ReadSignal<u64>,
) -> ViewportStreamState {
    let mut latest = use_signal(|| None::<TaggedFrame>);
    let live_target = move || {
        let connected = daemon_connected();
        let generation = connection_generation();
        ticket_id().filter(|_| connected).map(|id| (id, generation))
    };
    // Read the live target during rendering, before the effect can switch subscriptions.
    let visible = use_memo(move || {
        let target = live_target();
        if let Some((source, frame)) = latest.read().as_ref()
            && target.as_ref() == Some(source)
        {
            return frame.clone();
        }
        ViewportStreamFrame {
            status: if target.is_some() {
                ViewportStreamStatus::Connecting
            } else {
                ViewportStreamStatus::Idle
            },
            snapshot: None,
        }
    });

    let (targets, target_rx) = use_hook(|| watch::channel::<Option<ViewportTarget>>(None));
    use_effect(move || {
        let target = live_target();
        targets.send_if_modified(|current| {
            if *current == target {
                return false;
            }
            *current = target;
            true
        });
    });

    use_coroutine(move |_: UnboundedReceiver<()>| {
        let endpoint = endpoint.clone();
        let mut targets = target_rx.clone();
        async move {
            loop {
                let target = targets.borrow_and_update().clone();
                latest.set(None);
                if let Some(target) = target {
                    tokio::select! {
                        biased;
                        change = targets.changed() => {
                            if change.is_err() {
                                break;
                            }
                            continue;
                        }
                        () = forward_viewport(endpoint.clone(), target, latest) => {}
                    }
                }
                if targets.changed().await.is_err() {
                    break;
                }
            }
        }
    });

    use_hook(|| ViewportStreamState {
        snapshot: visible.map(|frame| &frame.snapshot).into(),
        status: visible.map(|frame| &frame.status).into(),
    })
}
