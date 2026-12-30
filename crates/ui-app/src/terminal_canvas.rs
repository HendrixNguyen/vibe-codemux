//! Standalone terminal viewport rendering and coalesced PTY resize delivery.

use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
    fmt::{self, Write as _},
    rc::Rc,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use core_protocol::{ClientRequest, ControlReply, RequestError, StyledRun, Vt100Snapshot};
use dioxus::{core::queue_effect, prelude::*};
use tokio::sync::{Notify, oneshot};

use crate::control_command::{CommandError, send_command};
use crate::layout_split::LayoutResizeSync;
use crate::pty_input::PtyTargetKind;
use crate::terminal_links::{
    LinkOpener, RowLinkSegment, extract_snapshot_links, is_link_open_click,
};

pub const DEFAULT_FG: [u8; 3] = [212, 212, 216];
pub const DEFAULT_BG: [u8; 3] = [5, 5, 7];
pub const MAX_TERMINAL_CELLS: u32 = 16_384;
pub const TERMINAL_FONT_SIZE_PX: u16 = 13;
pub const TERMINAL_LINE_HEIGHT_PX: u16 = 18;
pub const DEFAULT_CELL_WIDTH_PX: f64 = 7.8;
pub const DEFAULT_CELL_HEIGHT_PX: f64 = TERMINAL_LINE_HEIGHT_PX as f64;
pub const DEFAULT_RESIZE_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_RESIZE_DEBOUNCE: Duration = Duration::from_millis(20);

pub const TERMINAL_CANVAS_ID: &str = "vt100-terminal-canvas";
pub const TERMINAL_CANVAS_CLASS: &str = "relative h-full w-full min-h-0 min-w-0 overflow-hidden bg-[#050507] p-2 font-mono text-[13px] leading-[18px] text-zinc-300 outline-none focus-visible:outline focus-visible:-outline-offset-2 focus-visible:outline-emerald-500 select-text cursor-text";
pub const TERMINAL_GRID_CLASS: &str = "relative h-full w-full min-h-0 min-w-0 overflow-hidden";
pub const TERMINAL_ROW_CLASS: &str = "h-[18px] whitespace-pre leading-[18px]";
pub const TERMINAL_CURSOR_CLASS: &str =
    "terminal-cursor pointer-events-none absolute w-[1ch] h-[18px] bg-amber-400/80";
pub const TERMINAL_EMPTY_CLASS: &str =
    "flex h-full w-full items-center justify-center font-mono text-xs text-zinc-500";
pub const TERMINAL_LINK_CLASS: &str = "underline text-cyan-300 hover:text-zinc-100";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellMetrics {
    pub width_px: f64,
    pub height_px: f64,
}

impl Default for CellMetrics {
    fn default() -> Self {
        Self {
            width_px: DEFAULT_CELL_WIDTH_PX,
            height_px: DEFAULT_CELL_HEIGHT_PX,
        }
    }
}

/// Computes (rows, cols) within the daemon's cell limit from finite, positive inputs.
pub fn compute_grid_size(
    width_px: f64,
    height_px: f64,
    cell_width_px: f64,
    cell_height_px: f64,
) -> Option<(u16, u16)> {
    if [width_px, height_px, cell_width_px, cell_height_px]
        .into_iter()
        .any(|value| !value.is_finite() || value <= 0.0)
    {
        return None;
    }

    let limit = f64::from(MAX_TERMINAL_CELLS);
    let mut cols = (width_px / cell_width_px).floor().clamp(1.0, limit);
    let mut rows = (height_px / cell_height_px).floor().clamp(1.0, limit);
    let cells = rows * cols;
    if cells > limit {
        let scale = (limit / cells).sqrt();
        rows = (rows * scale).floor().max(1.0);
        cols = (cols * scale).floor().max(1.0);
    }
    let cols = cols as u16;
    let rows = (rows as u16).min((MAX_TERMINAL_CELLS / u32::from(cols)) as u16);
    Some((rows, cols))
}

/// Formats the non-default visual attributes of a run as inline CSS.
pub fn format_run_style(run: &StyledRun) -> Option<String> {
    let mut style = String::new();
    for (property, rgb, default) in [
        ("color", run.foreground, DEFAULT_FG),
        ("background-color", run.background, DEFAULT_BG),
    ] {
        if rgb != default {
            let [r, g, b] = rgb;
            write!(style, "{property}:rgb({r},{g},{b});").expect("writing to String");
        }
    }
    for (enabled, declaration) in [
        (run.bold, "font-weight:700;"),
        (run.italic, "font-style:italic;"),
        (run.underline, "text-decoration:underline;"),
    ] {
        if enabled {
            style.push_str(declaration);
        }
    }
    (!style.is_empty()).then_some(style)
}

pub fn format_link_run_style(run: &StyledRun) -> String {
    let mut style = format_run_style(run).unwrap_or_default();
    style.push_str("cursor:pointer;");
    style
}

pub fn format_link_tooltip(url: &str) -> String {
    format!("Ctrl+Click to open: {url}")
}

/// Returns whether the snapshot has a visible cursor on an existing row.
pub fn should_render_cursor(snapshot: &Vt100Snapshot) -> bool {
    snapshot.cursor_visible && usize::from(snapshot.cursor_y) < snapshot.rows.len()
}

/// Positions the overlay relative to the zero-padding grid.
pub fn cursor_overlay_style(cursor_x: u16, cursor_y: u16) -> String {
    let top = u32::from(cursor_y) * u32::from(TERMINAL_LINE_HEIGHT_PX);
    format!("left:{cursor_x}ch;top:{top}px;height:{TERMINAL_LINE_HEIGHT_PX}px;")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyResizeConfig {
    pub timeout: Duration,
    pub debounce: Duration,
}

impl Default for PtyResizeConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_RESIZE_TIMEOUT,
            debounce: DEFAULT_RESIZE_DEBOUNCE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyResizeError {
    InvalidInput,
    Closed,
    Cancelled,
    ConnectFailed,
    ReplyLost,
    Rejected(RequestError),
}

impl PtyResizeError {
    pub fn is_recoverable(self) -> bool {
        matches!(
            self,
            Self::Rejected(RequestError::Busy | RequestError::InvalidRequest)
        )
    }
}

impl fmt::Display for PtyResizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "invalid PTY resize input",
            Self::Closed => "PTY resize dispatcher is closed",
            Self::Cancelled => "PTY resize was cancelled",
            Self::ConnectFailed => "could not connect for PTY resize",
            Self::ReplyLost => "PTY resize reply was lost",
            Self::Rejected(code) => return write!(f, "PTY resize rejected ({code:?})"),
        })
    }
}

impl std::error::Error for PtyResizeError {}

type GridSize = (u16, u16);
type ResizeResult = Result<(), PtyResizeError>;

#[derive(Default)]
struct ResizeShared {
    pending: Option<GridSize>,
    last_accepted: Option<GridSize>,
    last_delivered: Option<GridSize>,
    in_flight: bool,
    closed: bool,
    generation: u64,
    waiters: Vec<(u64, oneshot::Sender<ResizeResult>)>,
    last_error: Option<PtyResizeError>,
    unreported: Option<PtyResizeError>,
}

impl ResizeShared {
    fn complete(&mut self, generation: u64) {
        // A delivered size also settles any submissions it superseded.
        let count = self
            .waiters
            .partition_point(|(target, _)| *target <= generation);
        for (_, reply) in self.waiters.drain(..count) {
            if reply.send(self.unreported.map_or(Ok(()), Err)).is_ok() {
                self.unreported = None;
            }
        }
    }

    fn fail(&mut self, error: PtyResizeError) {
        self.last_error = Some(error);
        self.closed = true;
        self.pending = None;
        self.in_flight = false;
        for (_, reply) in self.waiters.drain(..) {
            let _ = reply.send(Err(error));
        }
    }
}

#[derive(Default)]
struct ResizeQueue {
    state: Mutex<ResizeShared>,
    ready: Notify,
}

/// Owns the single latest-wins PTY resize worker for an endpoint and ticket.
pub struct PtyResizeDispatcher {
    queue: Arc<ResizeQueue>,
    cancel: Option<oneshot::Sender<()>>,
    completion: oneshot::Receiver<ResizeResult>,
    worker: Option<JoinHandle<()>>,
}

impl PtyResizeDispatcher {
    pub fn new(endpoint: OsString, ticket_id: String) -> Result<Self, PtyResizeError> {
        Self::with_config(endpoint, ticket_id, PtyResizeConfig::default())
    }

    pub fn with_config(
        endpoint: OsString,
        ticket_id: String,
        config: PtyResizeConfig,
    ) -> Result<Self, PtyResizeError> {
        Self::for_target(endpoint, ticket_id, config, PtyTargetKind::Ticket)
    }

    pub fn for_auth_session(
        endpoint: OsString,
        session_id: String,
        config: PtyResizeConfig,
    ) -> Result<Self, PtyResizeError> {
        Self::for_target(endpoint, session_id, config, PtyTargetKind::AuthSession)
    }

    fn for_target(
        endpoint: OsString,
        ticket_id: String,
        config: PtyResizeConfig,
        target_kind: PtyTargetKind,
    ) -> Result<Self, PtyResizeError> {
        if endpoint.is_empty() || ticket_id.is_empty() || config.timeout.is_zero() {
            return Err(PtyResizeError::InvalidInput);
        }

        // Spawn before building the runtime so a spawn error cannot drop a Tokio
        // runtime on an async UI caller.
        let (start, startup) = std::sync::mpsc::channel::<tokio::runtime::Runtime>();
        let (cancel, mut cancelled) = oneshot::channel();
        let (completed, completion) = oneshot::channel();
        let queue = Arc::new(ResizeQueue::default());
        let worker_queue = Arc::clone(&queue);
        let worker = thread::Builder::new()
            .name("fleet-ui-pty-resize".into())
            .spawn(move || {
                let Ok(runtime) = startup.recv() else {
                    return;
                };
                let result = runtime.block_on(run_resize_worker(
                    &worker_queue,
                    &endpoint,
                    &ticket_id,
                    target_kind,
                    config,
                    &mut cancelled,
                ));
                drop(runtime);
                let _ = completed.send(result);
            })
            .map_err(|_| PtyResizeError::ConnectFailed)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build();
        match runtime {
            Ok(runtime) => {
                if let Err(error) = start.send(runtime) {
                    error.0.shutdown_background();
                    let _ = worker.join();
                    return Err(PtyResizeError::ConnectFailed);
                }
            }
            Err(_) => {
                drop(start);
                let _ = worker.join();
                return Err(PtyResizeError::ConnectFailed);
            }
        }

        Ok(Self {
            queue,
            cancel: Some(cancel),
            completion,
            worker: Some(worker),
        })
    }

    /// Queues the latest size without waiting for IPC. Returns false for a duplicate.
    pub fn submit(&self, rows: u16, cols: u16) -> Result<bool, PtyResizeError> {
        if rows == 0 || cols == 0 || u32::from(rows) * u32::from(cols) > MAX_TERMINAL_CELLS {
            return Err(PtyResizeError::InvalidInput);
        }
        let size = (rows, cols);
        let mut state = self.queue.state.lock().unwrap();
        if state.closed {
            return Err(PtyResizeError::Closed);
        }
        if state.last_accepted == Some(size) {
            return Ok(false);
        }
        state.last_accepted = Some(size);
        state.generation += 1;
        let wake = state.pending.replace(size).is_none();
        drop(state);
        if wake {
            self.queue.ready.notify_one();
        }
        Ok(true)
    }

    /// Reads the latest worker error without clearing it.
    pub fn last_error(&self) -> Option<PtyResizeError> {
        self.queue.state.lock().unwrap().last_error
    }

    /// Waits for the resizes accepted up to this call and reports any unreported error.
    pub async fn flush(&self) -> ResizeResult {
        let received = {
            let mut state = self.queue.state.lock().unwrap();
            if let Some(error) = state.last_error.filter(|error| !error.is_recoverable()) {
                return Err(error);
            }
            if state.pending.is_none() && !state.in_flight {
                return state.unreported.take().map_or(Ok(()), Err);
            }
            let (reply, received) = oneshot::channel();
            let generation = state.generation;
            state.waiters.push((generation, reply));
            received
        };
        received.await.unwrap_or(Err(PtyResizeError::Closed))
    }

    /// Drains the latest pending size and joins the worker.
    pub async fn shutdown(mut self) -> ResizeResult {
        self.close_admission();
        let result = (&mut self.completion)
            .await
            .unwrap_or(Err(PtyResizeError::Closed));
        let worker = self.worker.take().expect("dispatcher owns its worker");
        worker.join().map_err(|_| PtyResizeError::Closed)?;
        result
    }

    fn close_admission(&self) {
        self.queue.state.lock().unwrap().closed = true;
        self.queue.ready.notify_one();
    }
}

impl Drop for PtyResizeDispatcher {
    fn drop(&mut self) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.close_admission();
        crate::worker_cleanup::join_worker_bounded(worker, "fleet-ui-pty-resize-cleanup");
    }
}

async fn run_resize_worker(
    queue: &ResizeQueue,
    endpoint: &OsStr,
    ticket_id: &str,
    target_kind: PtyTargetKind,
    config: PtyResizeConfig,
    cancel: &mut oneshot::Receiver<()>,
) -> ResizeResult {
    let result = drain_resizes(queue, endpoint, ticket_id, target_kind, config, cancel).await;
    if let Err(error) = result
        && !error.is_recoverable()
    {
        queue.state.lock().unwrap().fail(error);
    }
    result
}

async fn drain_resizes(
    queue: &ResizeQueue,
    endpoint: &OsStr,
    ticket_id: &str,
    target_kind: PtyTargetKind,
    config: PtyResizeConfig,
    cancel: &mut oneshot::Receiver<()>,
) -> ResizeResult {
    loop {
        if !matches!(cancel.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            return Err(PtyResizeError::Cancelled);
        }

        let pending = {
            let mut state = queue.state.lock().unwrap();
            let pending = state.pending.is_some();
            if !pending && state.closed {
                return state.unreported.take().map_or(Ok(()), Err);
            }
            pending
        };
        if !pending {
            tokio::select! {
                biased;
                _ = &mut *cancel => return Err(PtyResizeError::Cancelled),
                _ = queue.ready.notified() => continue,
            }
        }

        if !config.debounce.is_zero() {
            let delay = tokio::time::sleep(config.debounce);
            tokio::pin!(delay);
            while !queue.state.lock().unwrap().closed {
                tokio::select! {
                    biased;
                    _ = &mut *cancel => return Err(PtyResizeError::Cancelled),
                    _ = &mut delay => break,
                    _ = queue.ready.notified() => {}
                }
            }
        }

        let (size, generation) = {
            let mut state = queue.state.lock().unwrap();
            let size = state
                .pending
                .take()
                .expect("only the worker removes pending sizes");
            let generation = state.generation;
            if state.last_delivered == Some(size) {
                state.complete(generation);
                continue;
            }
            state.in_flight = true;
            (size, generation)
        };

        let (rows, cols) = size;
        let request = match target_kind {
            PtyTargetKind::Ticket => ClientRequest::PtyResize {
                ticket_id: ticket_id.to_owned(),
                rows,
                cols,
            },
            PtyTargetKind::AuthSession => ClientRequest::AuthPtyResize {
                session_id: ticket_id.to_owned(),
                rows,
                cols,
            },
        };
        let result = tokio::select! {
            biased;
            _ = &mut *cancel => return Err(PtyResizeError::Cancelled),
            reply = send_command(endpoint, request, config.timeout) => reply,
        };
        let result = match result {
            Ok(ControlReply::Ok { .. }) => Ok(()),
            Ok(ControlReply::Error { code }) => Err(PtyResizeError::Rejected(code)),
            Err(CommandError::InvalidRequest) => Err(PtyResizeError::InvalidInput),
            Err(CommandError::ConnectFailed) => Err(PtyResizeError::ConnectFailed),
            Ok(
                ControlReply::RemoveInspection { .. }
                | ControlReply::RemoveResult { .. }
                | ControlReply::AuthSessionStarted { .. }
                | ControlReply::Harnesses { .. }
                | ControlReply::Status { .. }
                | ControlReply::Diff { .. },
            )
            | Err(CommandError::ReplyLost) => Err(PtyResizeError::ReplyLost),
        };

        let mut state = queue.state.lock().unwrap();
        match result {
            Ok(()) => state.last_delivered = Some(size),
            Err(error) if error.is_recoverable() => {
                state.last_error = Some(error);
                state.unreported.get_or_insert(error);
                if state.pending.is_none() && state.last_accepted == Some(size) {
                    state.last_accepted = None;
                }
            }
            Err(error) => return Err(error),
        }
        state.in_flight = false;
        state.complete(generation);
    }
}

#[derive(Default)]
struct ResizeController {
    endpoint: OsString,
    ticket_id: String,
    target_kind: PtyTargetKind,
    last_observed_size: Option<GridSize>,
    dispatcher: Option<PtyResizeDispatcher>,
}

impl ResizeController {
    fn switch_target(
        &mut self,
        endpoint: &OsStr,
        ticket_id: &str,
        target_kind: PtyTargetKind,
        config: PtyResizeConfig,
    ) -> Option<GridSize> {
        if self.endpoint == endpoint
            && self.ticket_id == ticket_id
            && self.target_kind == target_kind
        {
            return None;
        }
        self.dispatcher = None;
        self.endpoint = endpoint.to_owned();
        self.ticket_id = ticket_id.to_owned();
        self.target_kind = target_kind;
        let size = self.last_observed_size?;
        self.dispatch(size, config);
        Some(size)
    }

    fn observe(&mut self, size: GridSize, config: PtyResizeConfig) -> bool {
        if self.last_observed_size == Some(size) {
            return false;
        }
        self.last_observed_size = Some(size);
        self.dispatch(size, config);
        true
    }

    fn dispatch(&mut self, (rows, cols): GridSize, config: PtyResizeConfig) {
        if self.dispatcher.is_none() && !self.endpoint.is_empty() && !self.ticket_id.is_empty() {
            self.dispatcher = PtyResizeDispatcher::for_target(
                self.endpoint.clone(),
                self.ticket_id.clone(),
                config,
                self.target_kind,
            )
            .ok();
        }
        if let Some(dispatcher) = &self.dispatcher {
            let _ = dispatcher.submit(rows, cols);
        }
    }
}

#[component]
pub fn TerminalRow(
    row_index: usize,
    runs: Vec<StyledRun>,
    #[props(default)] links: Vec<RowLinkSegment>,
) -> Element {
    let opener =
        use_hook(|| try_consume_context::<LinkOpener>().unwrap_or_else(LinkOpener::native));

    rsx! {
        div {
            class: TERMINAL_ROW_CLASS,
            "data-terminal-row": "{row_index}",
            if links.is_empty() {
                {runs.iter().enumerate().map(|(i, run)| plain_span(i, run))}
            } else {
                {links.iter().enumerate().map(|(i, segment)| match &segment.url {
                    Some(url) => link_span(i, &segment.run, url, opener.clone()),
                    None => plain_span(i, &segment.run),
                })}
            }
        }
    }
}

fn plain_span(index: usize, run: &StyledRun) -> Element {
    rsx! { span { key: "{index}", style: format_run_style(run), "{run.text}" } }
}

fn link_span(index: usize, run: &StyledRun, url: &Arc<str>, opener: LinkOpener) -> Element {
    let target = Arc::clone(url);
    rsx! {
        span {
            key: "{index}",
            class: TERMINAL_LINK_CLASS,
            style: format_link_run_style(run),
            title: format_link_tooltip(url),
            "data-terminal-link": "true",
            "data-link-url": "{url}",
            onmousedown: move |event| {
                // Mouse-down can focus the WebView canvas before click.
                prevent_link_default(&event);
            },
            onclick: move |event| {
                if prevent_link_default(&event) {
                    event.stop_propagation();
                    let _ = opener.open(&target);
                }
            },
            "{run.text}"
        }
    }
}

fn prevent_link_default(event: &MouseEvent) -> bool {
    let opens = is_link_open_click(event.modifiers(), event.trigger_button());
    if opens {
        event.prevent_default();
    }
    opens
}

pub enum DomPasteRequest {
    Payload(Vec<u8>),
    DeliveryFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DomPasteStatus {
    Accepted,
    Invalid,
    Obsolete,
}

#[cfg(feature = "desktop")]
const DOM_PASTE_LISTENER: &str = r#"
    (() => {
        const path = '__FLEET_PASTE_PATH__';
        window.__fleetPasteAbort?.abort();
        const ac = new AbortController();
        ac.path = path;
        window.__fleetPasteAbort = ac;
        // Delegate so installation can precede the next Dioxus render.
        document.addEventListener('paste', async (event) => {
            const canvas = event.target.closest?.('[data-terminal-canvas="true"]');
            if (canvas?.dataset.fleetPastePath !== path) return;
            event.preventDefault();
            event.stopPropagation();
            // Use the native DOM event channel so a failed fetch can still
            // report an error. The event carries only the bridge identity.
            const reportFailure = () => {
                if (!ac.signal.aborted && canvas.isConnected && canvas.dataset.fleetPastePath === path) {
                    canvas.dispatchEvent(new CompositionEvent('compositionend', {
                        data: path,
                        bubbles: true,
                    }));
                }
            };
            try {
                const text = event.clipboardData?.getData('text/plain') ?? '';
                if (!text) return;
                const response = await fetch(new URL('/' + path, window.location.href), {
                    method: 'POST',
                    body: text,
                    signal: ac.signal,
                });
                if (!response.ok) reportFailure();
            } catch (error) {
                if (error?.name !== 'AbortError' || !ac.signal.aborted) reportFailure();
            }
        }, { capture: true, signal: ac.signal });
        return true;
    })()
"#;

#[cfg(feature = "desktop")]
fn release_dom_paste(desktop: &dioxus::desktop::DesktopContext, path: &str) {
    desktop.remove_asset_handler(path);
    let _ = desktop.webview.evaluate_script(&format!(
        "if (window.__fleetPasteAbort?.path === '{path}') {{
            window.__fleetPasteAbort.abort();
            window.__fleetPasteAbort = null;
        }}"
    ));
}

type DomPasteHandler = Callback<(u64, DomPasteRequest), DomPasteStatus>;

/// Routes native DOM paste requests to the callback for this mounted canvas.
#[derive(Clone, Copy)]
pub struct TerminalDomPasteDispatcher(pub Callback<DomPasteRequest, DomPasteStatus>);

#[cfg(feature = "desktop")]
fn use_dom_paste_bridge(
    active: bool,
    epoch: u64,
    receive: Option<DomPasteHandler>,
) -> Option<String> {
    use dioxus::desktop::{AssetRequest, DesktopContext, wry::http};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_MOUNT: AtomicU64 = AtomicU64::new(0);
    let mount = use_hook(|| NEXT_MOUNT.fetch_add(1, Ordering::Relaxed));
    let desktop = try_use_context::<DesktopContext>().map(|desktop| Rc::downgrade(&desktop));
    let path = (active && receive.is_some() && desktop.is_some())
        .then(|| format!("fleet-terminal-paste-{mount}-{epoch}"));
    let registered = use_hook(|| Rc::new(RefCell::new(None::<String>)));
    use_effect(use_reactive((&path, &epoch), {
        let desktop = desktop.clone();
        let registered = Rc::clone(&registered);
        move |(path, epoch)| {
            let Some(desktop) = desktop.as_ref().and_then(|desktop| desktop.upgrade()) else {
                return;
            };
            if let Some(previous) = registered.replace(path.clone()) {
                release_dom_paste(&desktop, &previous);
            }
            let (Some(path), Some(receive)) = (path, receive) else {
                return;
            };
            desktop.register_asset_handler(path.clone(), {
                let path = path.clone();
                let registered = Rc::clone(&registered);
                move |request: AssetRequest, responder| {
                    let status = if registered.borrow().as_deref() != Some(&path)
                        || request.uri().path().strip_prefix('/') != Some(&path)
                    {
                        http::StatusCode::GONE
                    } else if request.method() != http::Method::POST {
                        http::StatusCode::METHOD_NOT_ALLOWED
                    } else {
                        match receive.call((epoch, DomPasteRequest::Payload(request.into_body()))) {
                            DomPasteStatus::Accepted => http::StatusCode::OK,
                            DomPasteStatus::Invalid => http::StatusCode::BAD_REQUEST,
                            DomPasteStatus::Obsolete => http::StatusCode::GONE,
                        }
                    };
                    let mut response = http::Response::new(Vec::<u8>::new());
                    *response.status_mut() = status;
                    responder.respond(response);
                }
            });
            let script = DOM_PASTE_LISTENER.replace("__FLEET_PASTE_PATH__", &path);
            let Some(installation) = crate::clipboard::evaluate_webview(&desktop, &script) else {
                receive.call((epoch, DomPasteRequest::DeliveryFailed));
                return;
            };
            let registered = Rc::clone(&registered);
            spawn(async move {
                if installation.await.as_deref() != Some("true")
                    && registered.borrow().as_deref() == Some(&path)
                {
                    receive.call((epoch, DomPasteRequest::DeliveryFailed));
                }
            });
        }
    }));
    use_drop(move || {
        if let Some(path) = registered.take()
            && let Some(desktop) = desktop.and_then(|desktop| desktop.upgrade())
        {
            release_dom_paste(&desktop, &path);
        }
    });
    path
}

#[component]
pub fn Vt100TerminalCanvas(
    snapshot: ReadSignal<Option<Vt100Snapshot>>,
    ticket_id: String,
    endpoint: OsString,
    #[props(default)] target_kind: PtyTargetKind,
    #[props(default)] canvas_id: Option<&'static str>,
    #[props(default)] cell_metrics: CellMetrics,
    #[props(default)] resize_config: PtyResizeConfig,
    #[props(default)] resize_sync_epoch: u64,
    #[props(default)] on_resize: Option<EventHandler<(u16, u16)>>,
    #[props(default)] on_click: Option<EventHandler<MouseEvent>>,
    #[props(default)] on_keydown: Option<EventHandler<KeyboardEvent>>,
    #[props(default)] on_mounted: Option<EventHandler<MountedEvent>>,
    #[props(default)] on_focus: Option<EventHandler<FocusEvent>>,
    #[props(default)] passthrough_active: bool,
    #[props(default)] paste_epoch: u64,
    #[props(default)] on_dom_paste: Option<DomPasteHandler>,
    #[props(default)] on_context_paste: Option<EventHandler<()>>,
) -> Element {
    let receive = use_callback(move |request| {
        on_dom_paste.map_or(DomPasteStatus::Obsolete, |handler| handler.call(request))
    });
    let dispatch = use_callback(move |request| receive.call((paste_epoch, request)));
    let dispatcher = use_context_provider(|| TerminalDomPasteDispatcher(dispatch));
    #[cfg(feature = "desktop")]
    let bridge_path = use_dom_paste_bridge(
        passthrough_active,
        paste_epoch,
        on_dom_paste.map(|_| receive),
    );
    #[cfg(not(feature = "desktop"))]
    let bridge_path = None::<String>;
    let controller = use_hook(|| Rc::new(RefCell::new(ResizeController::default())));
    let mut grid_element = use_signal(|| None::<Rc<MountedData>>);
    let sync_signal = try_use_context::<LayoutResizeSync>().map(|sync| sync.0);
    let effective_sync_epoch = resize_sync_epoch.wrapping_add(sync_signal.map_or(0, |s| s()));
    let mut last_sync_epoch = use_signal(|| effective_sync_epoch);
    use_effect({
        let controller = Rc::clone(&controller);
        move || {
            let sync_epoch = resize_sync_epoch.wrapping_add(sync_signal.map_or(0, |s| s()));
            if sync_epoch == *last_sync_epoch.peek() {
                return;
            }
            last_sync_epoch.set(sync_epoch);
            let Some(grid) = grid_element.peek().clone() else {
                return;
            };
            let controller = Rc::clone(&controller);
            spawn(async move {
                if let Ok(rect) = grid.get_client_rect().await
                    && let Some(size) = compute_grid_size(
                        rect.width(),
                        rect.height(),
                        cell_metrics.width_px,
                        cell_metrics.height_px,
                    )
                    && controller.borrow_mut().observe(size, resize_config)
                    && let Some(handler) = on_resize
                {
                    handler.call(size);
                }
            });
        }
    });
    use_drop({
        let controller = Rc::clone(&controller);
        move || {
            controller.borrow_mut().dispatcher = None;
        }
    });
    let transferred =
        controller
            .borrow_mut()
            .switch_target(&endpoint, &ticket_id, target_kind, resize_config);
    if let Some(size) = transferred
        && let Some(handler) = on_resize
    {
        queue_effect(move || handler.call(size));
    }

    let snapshot = snapshot.read();
    let row_links = snapshot.as_ref().map(extract_snapshot_links);
    rsx! {
        section {
            id: canvas_id.unwrap_or(TERMINAL_CANVAS_ID),
            class: TERMINAL_CANVAS_CLASS,
            role: "region",
            aria_label: "Terminal output",
            tabindex: "0",
            "data-terminal-canvas": "true",
            "data-ticket-id": "{ticket_id}",
            "data-passthrough-target": "true",
            "data-fleet-paste-path": bridge_path.clone(),
            oncompositionend: move |event| {
                if let Some(path) = &bridge_path
                    && event.data().data() == *path
                {
                    dispatcher.0.call(DomPasteRequest::DeliveryFailed);
                }
            },
            oncontextmenu: move |event| {
                if passthrough_active && let Some(handler) = on_context_paste {
                    event.prevent_default();
                    event.stop_propagation();
                    handler.call(());
                }
            },
            onmounted: move |event| {
                if let Some(handler) = on_mounted {
                    handler.call(event);
                }
            },
            onfocus: move |event| {
                if let Some(handler) = on_focus {
                    handler.call(event);
                }
            },
            onclick: move |event| {
                if let Some(handler) = on_click {
                    handler.call(event);
                }
            },
            onkeydown: move |event| {
                if let Some(handler) = on_keydown {
                    handler.call(event);
                }
            },
            div {
                class: TERMINAL_GRID_CLASS,
                "data-terminal-grid": "true",
                onmounted: move |event: MountedEvent| {
                    grid_element.set(Some(event.data()));
                },
                onresize: move |event| {
                    let data = event.data();
                    let size = data.get_content_box_size().or_else(|_| data.get_border_box_size());
                    if let Ok(size) = size
                        && let Some(grid) = compute_grid_size(
                            size.width,
                            size.height,
                            cell_metrics.width_px,
                            cell_metrics.height_px,
                        )
                        && controller.borrow_mut().observe(grid, resize_config)
                        && let Some(handler) = on_resize
                    {
                        handler.call(grid);
                    }
                },
                if let Some((snap, row_links)) = snapshot.as_ref().zip(row_links) {
                    for (row_index, (runs, links)) in snap.rows.iter().zip(row_links).enumerate() {
                        TerminalRow { key: "{row_index}", row_index, runs: runs.clone(), links }
                    }
                    if should_render_cursor(snap) {
                        span {
                            class: TERMINAL_CURSOR_CLASS,
                            "data-terminal-cursor": "true",
                            aria_hidden: "true",
                            style: cursor_overlay_style(snap.cursor_x, snap.cursor_y),
                        }
                    }
                } else {
                    div {
                        class: TERMINAL_EMPTY_CLASS,
                        "data-terminal-empty": "true",
                        "Waiting for terminal output…"
                    }
                }
            }
        }
    }
}
