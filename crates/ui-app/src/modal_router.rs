use std::{cell::RefCell, ffi::OsString, rc::Rc};

use core_protocol::{RequestError, TerminalKeybindings, Vt100Snapshot};
use dioxus::{core::Task, prelude::*};

use crate::{
    chrome::InputMode,
    clipboard::{ClipboardError, ClipboardService, SelectionReader},
    fleet_state::FleetUiState,
    inspection_drawer::{DrawerDiffPane, DrawerView, reconcile_project_change, stream_notice},
    pty_input::{
        MAX_PTY_INPUT_BYTES, PtyInputConfig, PtyInputDispatcher, PtyInputError, encode_key,
        matches_key_chord, normalize_and_chunk_paste,
    },
    terminal_canvas::{DomPasteRequest, DomPasteStatus, Vt100TerminalCanvas},
    viewport_stream::ViewportStreamStatus,
};

const ENTER_BLOCKING_MODIFIERS: Modifiers = Modifiers::CONTROL
    .union(Modifiers::ALT)
    .union(Modifiers::META)
    .union(Modifiers::SHIFT)
    .union(Modifiers::SUPER)
    .union(Modifiers::HYPER)
    .union(Modifiers::ALT_GRAPH);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassthroughContext {
    pub mode: InputMode,
    pub drawer_open: bool,
    pub drawer_view: DrawerView,
    pub daemon_connected: bool,
    pub in_text_input: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PassthroughKeyAction {
    Composing,
    ExitPassthrough,
    Paste,
    Copy,
    ForwardBytes(Vec<u8>),
    Swallow,
}

pub fn can_enter_passthrough(ctx: PassthroughContext) -> bool {
    !ctx.in_text_input
        && can_enter_passthrough_by_click(
            ctx.mode,
            ctx.drawer_open,
            ctx.drawer_view,
            ctx.daemon_connected,
        )
}

pub fn can_enter_passthrough_by_click(
    mode: InputMode,
    drawer_open: bool,
    drawer_view: DrawerView,
    daemon_connected: bool,
) -> bool {
    mode == InputMode::Normal && drawer_open && drawer_view != DrawerView::Diff && daemon_connected
}

pub fn evaluate_enter_passthrough_key(
    ctx: PassthroughContext,
    key: &Key,
    modifiers: Modifiers,
    is_composing: bool,
    is_auto_repeating: bool,
) -> bool {
    !is_composing
        && !is_auto_repeating
        && !modifiers.intersects(ENTER_BLOCKING_MODIFIERS)
        && matches!(key, Key::Character(text) if text == "i")
        && can_enter_passthrough(ctx)
}

pub fn evaluate_passthrough_key(
    key: &Key,
    modifiers: Modifiers,
    is_composing: bool,
    is_auto_repeating: bool,
) -> PassthroughKeyAction {
    evaluate_passthrough_key_with_bindings(
        key,
        modifiers,
        is_composing,
        is_auto_repeating,
        &TerminalKeybindings::default(),
    )
}

pub fn evaluate_passthrough_key_with_bindings(
    key: &Key,
    modifiers: Modifiers,
    is_composing: bool,
    is_auto_repeating: bool,
    bindings: &TerminalKeybindings,
) -> PassthroughKeyAction {
    if is_composing {
        return PassthroughKeyAction::Composing;
    }
    for (chords, action) in [
        (
            &bindings.exit_passthrough,
            PassthroughKeyAction::ExitPassthrough,
        ),
        (&bindings.paste, PassthroughKeyAction::Paste),
        (&bindings.copy, PassthroughKeyAction::Copy),
    ] {
        if chords
            .iter()
            .any(|chord| matches_key_chord(chord, key, modifiers))
        {
            return if is_auto_repeating {
                PassthroughKeyAction::Swallow
            } else {
                action
            };
        }
    }
    encode_key(key, modifiers, false).map_or(
        PassthroughKeyAction::Swallow,
        PassthroughKeyAction::ForwardBytes,
    )
}

pub fn reconcile_passthrough_state(
    mode: InputMode,
    active_target: &mut Option<(String, u64)>,
    inspected_ticket: Option<&str>,
    drawer_view: DrawerView,
    daemon_connected: bool,
    connection_generation: u64,
) -> InputMode {
    reconcile_active_target(
        mode,
        active_target,
        eligible_target(
            inspected_ticket,
            drawer_view,
            daemon_connected,
            connection_generation,
        ),
    )
}

fn eligible_target(
    inspected_ticket: Option<&str>,
    drawer_view: DrawerView,
    daemon_connected: bool,
    connection_generation: u64,
) -> Option<(&str, u64)> {
    inspected_ticket
        .filter(|_| daemon_connected && drawer_view != DrawerView::Diff)
        .map(|id| (id, connection_generation))
}

fn reconcile_active_target(
    mode: InputMode,
    active_target: &mut Option<(String, u64)>,
    target: Option<(&str, u64)>,
) -> InputMode {
    if mode != InputMode::PtyPassthrough {
        *active_target = None;
        return mode;
    }
    if let Some((id, generation)) = target {
        let (active_id, active_generation) =
            active_target.get_or_insert_with(|| (id.to_owned(), generation));
        if active_id == id && *active_generation == generation {
            return mode;
        }
    }
    *active_target = None;
    InputMode::Normal
}

#[derive(Debug, PartialEq, Eq)]
pub enum DispatchErrorPolicy {
    KeepPassthrough(String),
    ExitPassthrough(String),
}

pub fn classify_dispatch_error(error: PtyInputError) -> DispatchErrorPolicy {
    let message = error.to_string();
    match error {
        PtyInputError::QueueFull
        | PtyInputError::Rejected(RequestError::Busy | RequestError::InvalidRequest) => {
            DispatchErrorPolicy::KeepPassthrough(message)
        }
        _ => DispatchErrorPolicy::ExitPassthrough(message),
    }
}

#[derive(PartialEq, Eq)]
struct PtyInputTarget {
    endpoint: OsString,
    ticket_id: String,
    connection_generation: u64,
}

struct InputWorker {
    target: PtyInputTarget,
    dispatcher: PtyInputDispatcher,
    monitor: Option<Task>,
    needs_flush: bool,
    accepted_seq: u64,
    draining: bool,
}

impl InputWorker {
    fn admit_chunks(
        &mut self,
        chunks: impl IntoIterator<Item = Vec<u8>>,
        seq: &mut u64,
    ) -> Result<(), PtyInputError> {
        for chunk in chunks {
            *seq += 1;
            match self.dispatcher.try_enqueue(chunk) {
                Ok(()) => {
                    self.accepted_seq = *seq;
                    self.needs_flush = true;
                }
                Err(PtyInputError::Closed) => {
                    // The barrier reports the worker's original terminal error.
                    self.needs_flush = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

struct PtyInputController {
    config: PtyInputConfig,
    active_target: Option<(String, u64)>,
    worker: Option<InputWorker>,
    attempt_seq: u64,
    min_alert_seq: u64,
    error_seq: Option<u64>,
}

impl PtyInputController {
    fn cancel(&mut self) {
        self.active_target = None;
        self.drop_worker();
    }

    fn drop_worker(&mut self) {
        if let Some(worker) = self.worker.take()
            && let Some(monitor) = worker.monitor
        {
            monitor.cancel();
        }
    }

    fn worker_for(&mut self, target: PtyInputTarget) -> Result<&mut InputWorker, PtyInputError> {
        if self
            .worker
            .as_ref()
            .is_none_or(|worker| worker.target != target)
        {
            self.drop_worker();
            let dispatcher = PtyInputDispatcher::with_config(
                target.endpoint.clone(),
                target.ticket_id.clone(),
                self.config,
            )?;
            self.worker = Some(InputWorker {
                target,
                dispatcher,
                monitor: None,
                needs_flush: false,
                accepted_seq: 0,
                draining: false,
            });
        }
        Ok(self.worker.as_mut().expect("worker for the active target"))
    }
}

struct TerminalMount {
    ticket_id: String,
    generation: u64,
    element: Rc<MountedData>,
}

#[derive(Clone)]
struct PassthroughRouter {
    input: Rc<RefCell<PtyInputController>>,
    input_mode: Signal<InputMode>,
    paste_epoch: Signal<u64>,
    text_input_focused: Signal<bool>,
    inspected_ticket: Signal<Option<String>>,
    drawer_view: Signal<DrawerView>,
    fleet: FleetUiState,
    endpoint: OsString,
    last_project_path: Signal<Option<String>>,
    terminal_element: Signal<Option<TerminalMount>>,
    input_error: Signal<Option<String>>,
    focus_workspace: Callback<()>,
    bindings: Rc<TerminalKeybindings>,
    clipboard: ClipboardService,
    selection_reader: SelectionReader,
}

impl PassthroughRouter {
    fn context(&self) -> PassthroughContext {
        PassthroughContext {
            mode: *self.input_mode.peek(),
            drawer_open: self.inspected_ticket.peek().is_some(),
            drawer_view: *self.drawer_view.peek(),
            daemon_connected: *self.fleet.daemon_connected.peek(),
            in_text_input: *self.text_input_focused.peek(),
        }
    }

    fn focus_terminal(&self) {
        let router = self.clone();
        spawn(async move {
            let element = router
                .terminal_element
                .peek()
                .as_ref()
                .filter(|mount| {
                    *router.input_mode.peek() == InputMode::PtyPassthrough
                        && router.inspected_ticket.peek().as_ref() == Some(&mount.ticket_id)
                        && *router.fleet.connection_generation.peek() == mount.generation
                })
                .map(|mount| Rc::clone(&mount.element));
            if let Some(element) = element {
                let _ = element.set_focus(true).await;
            }
        });
    }

    fn restore_normal(&mut self) {
        if *self.input_mode.peek() == InputMode::PtyPassthrough {
            self.input_mode.set(InputMode::Normal);
            self.focus_workspace.call(());
        }
    }

    fn reconcile(&mut self) {
        let mut ticket = self.inspected_ticket.peek().clone();
        if reconcile_project_change(
            &mut self.last_project_path.write(),
            self.fleet.project_snapshot.peek().as_ref(),
            &mut ticket,
        ) {
            self.inspected_ticket.set(None);
        }
        let context = self.context();
        let generation = *self.fleet.connection_generation.peek();
        if !context.drawer_open || context.drawer_view == DrawerView::Diff {
            self.terminal_element.set(None);
        }

        let mut input = self.input.borrow_mut();
        let was_active = input.active_target.is_some();
        let target = eligible_target(
            ticket.as_deref(),
            context.drawer_view,
            context.daemon_connected,
            generation,
        );
        let next = reconcile_passthrough_state(
            context.mode,
            &mut input.active_target,
            ticket.as_deref(),
            context.drawer_view,
            context.daemon_connected,
            generation,
        );
        let worker_invalid = input.worker.as_ref().is_some_and(|worker| {
            context.mode == InputMode::ModalOpen
                || (context.mode == InputMode::Normal && !worker.draining)
                || target
                    != Some((
                        worker.target.ticket_id.as_str(),
                        worker.target.connection_generation,
                    ))
        });
        if worker_invalid {
            input.drop_worker();
        }
        drop(input);
        if worker_invalid || (was_active && next != InputMode::PtyPassthrough) {
            self.clear_input_error();
            self.restore_normal();
        }
    }

    fn enter(&mut self, move_focus: bool) {
        self.reconcile();
        let context = self.context();
        if !can_enter_passthrough_by_click(
            context.mode,
            context.drawer_open,
            context.drawer_view,
            context.daemon_connected,
        ) {
            return;
        }
        let ticket = self.inspected_ticket.peek().clone().expect("open drawer");
        let mut input = self.input.borrow_mut();
        input.active_target = Some((ticket, *self.fleet.connection_generation.peek()));
        input.min_alert_seq = input.attempt_seq;
        if let Some(worker) = &mut input.worker {
            worker.draining = false;
        }
        drop(input);
        self.clear_input_error();
        self.text_input_focused.set(false);
        *self.paste_epoch.write() += 1;
        self.input_mode.set(InputMode::PtyPassthrough);
        if move_focus {
            self.focus_terminal();
        }
    }

    fn exit_intentionally(&mut self) {
        let mut input = self.input.borrow_mut();
        input.active_target = None;
        input.min_alert_seq = input.attempt_seq;
        if let Some(worker) = &mut input.worker {
            if worker.monitor.is_some() {
                worker.draining = true;
            } else {
                input.drop_worker();
            }
        }
        drop(input);
        self.clear_input_error();
        self.restore_normal();
    }

    fn clear_input_error(&mut self) {
        self.input.borrow_mut().error_seq = None;
        self.input_error.set(None);
    }

    fn report_delivery(&mut self, seq: u64, result: Result<(), DispatchErrorPolicy>) {
        // A flush can finish after a newer key was rejected at admission or after exit.
        let (is_current, after_session_boundary) = {
            let input = self.input.borrow();
            (
                input.error_seq.is_none_or(|error_seq| error_seq <= seq),
                seq > input.min_alert_seq,
            )
        };
        match result {
            Err(DispatchErrorPolicy::ExitPassthrough(message)) => {
                let mut input = self.input.borrow_mut();
                input.cancel();
                input.error_seq = Some(seq);
                drop(input);
                self.restore_normal();
                self.input_error.set(Some(message));
            }
            Ok(()) if is_current && after_session_boundary => self.clear_input_error(),
            Err(DispatchErrorPolicy::KeepPassthrough(message))
                if is_current
                    && after_session_boundary
                    && *self.input_mode.peek() == InputMode::PtyPassthrough =>
            {
                self.input.borrow_mut().error_seq = Some(seq);
                self.input_error.set(Some(message));
            }
            _ => {}
        }
    }

    fn active_target(&mut self, expected: Option<(&str, u64)>) -> Option<(String, u64)> {
        self.reconcile();
        if *self.input_mode.peek() != InputMode::PtyPassthrough {
            return None;
        }
        self.input
            .borrow()
            .active_target
            .as_ref()
            .filter(|(id, generation)| {
                expected.is_none_or(|target| target == (id.as_str(), *generation))
            })
            .cloned()
    }

    fn send_paste_text(&mut self, expected: Option<(&str, u64)>, text: &str) {
        if self.active_target(expected).is_some() {
            self.send_chunks(normalize_and_chunk_paste(text, MAX_PTY_INPUT_BYTES));
        }
    }

    fn paste_from_clipboard(&mut self, expected: Option<(&str, u64)>) {
        let Some((id, generation)) = self.active_target(expected) else {
            return;
        };
        let target = Some((id.as_str(), generation));
        match self.clipboard.read_text() {
            Ok(Some(text)) => self.send_paste_text(target, &text),
            Err(error) if self.active_target(target).is_some() => {
                self.report_clipboard_error(error)
            }
            _ => {}
        }
    }

    fn copy_selection(&mut self) {
        let Some((id, generation)) = self.active_target(None) else {
            return;
        };
        let mut router = self.clone();
        spawn(async move {
            let target = Some((id.as_str(), generation));
            if router.active_target(target).is_some()
                && let Some(text) = router.selection_reader.read_selection().await
                && !text.is_empty()
                && router.active_target(target).is_some()
                && let Err(error) = router.clipboard.write_text(&text)
            {
                router.report_clipboard_error(error);
            }
        });
    }

    fn route_dom_paste(
        &mut self,
        id: &str,
        generation: u64,
        epoch: u64,
        request: DomPasteRequest,
    ) -> DomPasteStatus {
        if epoch != *self.paste_epoch.peek() || self.active_target(Some((id, generation))).is_none()
        {
            return DomPasteStatus::Obsolete;
        }
        match request {
            DomPasteRequest::Payload(bytes) => {
                let Ok(text) = String::from_utf8(bytes) else {
                    return DomPasteStatus::Invalid;
                };
                if text.is_empty() {
                    return DomPasteStatus::Invalid;
                }
                self.send_chunks(normalize_and_chunk_paste(&text, MAX_PTY_INPUT_BYTES));
            }
            DomPasteRequest::DeliveryFailed => {
                self.report_input_error("Terminal paste could not be delivered.".into());
            }
        }
        DomPasteStatus::Accepted
    }

    fn report_clipboard_error(&mut self, error: ClipboardError) {
        self.report_input_error(error.to_string());
    }

    fn report_input_error(&mut self, message: String) {
        let seq = {
            let mut input = self.input.borrow_mut();
            input.attempt_seq += 1;
            input.attempt_seq
        };
        self.report_delivery(seq, Err(DispatchErrorPolicy::KeepPassthrough(message)));
    }

    fn send_chunks(&mut self, chunks: impl IntoIterator<Item = Vec<u8>>) {
        let mut chunks = chunks.into_iter().peekable();
        if chunks.peek().is_none() {
            return;
        }
        let (seq, result) = {
            let mut input = self.input.borrow_mut();
            let Some((ticket_id, connection_generation)) = input.active_target.clone() else {
                return;
            };
            let target = PtyInputTarget {
                endpoint: self.endpoint.clone(),
                ticket_id,
                connection_generation,
            };
            let mut seq = input.attempt_seq;
            let result = match input.worker_for(target) {
                Ok(worker) => {
                    let result = worker.admit_chunks(chunks, &mut seq);
                    if worker.needs_flush && worker.monitor.is_none() {
                        worker.monitor = Some(spawn(self.clone().monitor_delivery()));
                    }
                    result
                }
                Err(error) => {
                    seq += 1;
                    Err(error)
                }
            };
            input.attempt_seq = seq;
            (seq, result)
        };
        if let Err(error) = result {
            self.report_delivery(seq, Err(classify_dispatch_error(error)));
        }
    }

    async fn monitor_delivery(mut self) {
        loop {
            let (flush_seq, flush) = {
                let mut input = self.input.borrow_mut();
                let worker = input.worker.as_mut().expect("monitor owns a live target");
                worker.needs_flush = false;
                (worker.accepted_seq, worker.dispatcher.flush_future())
            };
            let result = flush.await.map_err(classify_dispatch_error);
            let terminal_error = matches!(result, Err(DispatchErrorPolicy::ExitPassthrough(_)));
            let again = {
                let mut input = self.input.borrow_mut();
                let worker = input.worker.as_mut().expect("monitor owns a live target");
                let again = worker.needs_flush && !terminal_error;
                if !again {
                    // Detach the running task before any cleanup so it never cancels itself.
                    worker.monitor = None;
                    if worker.draining {
                        input.drop_worker();
                    }
                }
                again
            };
            self.report_delivery(flush_seq, result);
            if !again {
                return;
            }
        }
    }

    fn route_key(&mut self, event: KeyboardEvent) -> bool {
        if *self.input_mode.peek() != InputMode::PtyPassthrough {
            if evaluate_enter_passthrough_key(
                self.context(),
                &event.key(),
                event.modifiers(),
                event.is_composing(),
                event.is_auto_repeating(),
            ) {
                event.prevent_default();
                event.stop_propagation();
                self.enter(true);
                return true;
            }
            return false;
        }

        event.stop_propagation();
        self.reconcile();
        let action = evaluate_passthrough_key_with_bindings(
            &event.key(),
            event.modifiers(),
            event.is_composing(),
            event.is_auto_repeating(),
            &self.bindings,
        );
        if action == PassthroughKeyAction::Composing {
            return true;
        }
        event.prevent_default();
        if *self.input_mode.peek() == InputMode::PtyPassthrough {
            match action {
                PassthroughKeyAction::ExitPassthrough => self.exit_intentionally(),
                PassthroughKeyAction::Paste => self.paste_from_clipboard(None),
                PassthroughKeyAction::Copy => self.copy_selection(),
                PassthroughKeyAction::ForwardBytes(bytes) => self.send_chunks([bytes]),
                PassthroughKeyAction::Composing | PassthroughKeyAction::Swallow => {}
            }
        }
        true
    }
}

#[derive(Clone, Copy)]
pub struct TerminalPasteDispatcher {
    pub epoch: ReadSignal<u64>,
    pub request: Callback<(String, u64, u64, DomPasteRequest), DomPasteStatus>,
}

#[derive(Clone, Copy)]
pub(crate) struct PassthroughBindings {
    pub input_error: ReadSignal<Option<String>>,
    pub reconcile: Callback<()>,
    pub focus_terminal: Callback<()>,
    pub enter: Callback<bool>,
    pub exit_intentionally: Callback<()>,
    pub keydown: Callback<KeyboardEvent, bool>,
    pub mounted: Callback<(String, u64, MountedEvent)>,
    pub paste_from_dom: TerminalPasteDispatcher,
    pub paste_from_context_menu: Callback<(String, u64)>,
}

pub(crate) fn use_passthrough_router(
    fleet: FleetUiState,
    endpoint: OsString,
    input_mode: Signal<InputMode>,
    text_input_focused: Signal<bool>,
    inspected_ticket: Signal<Option<String>>,
    drawer_view: Signal<DrawerView>,
    focus_workspace: Callback<()>,
) -> PassthroughBindings {
    let input_error = use_signal(|| None);
    let paste_epoch = use_signal(|| 0);
    let mut terminal_element = use_signal(|| None);
    let router = PassthroughRouter {
        input: use_input_controller(),
        input_mode,
        paste_epoch,
        text_input_focused,
        inspected_ticket,
        drawer_view,
        fleet,
        endpoint,
        last_project_path: use_signal(|| None),
        terminal_element,
        input_error,
        focus_workspace,
        bindings: use_context(),
        clipboard: try_use_context().unwrap_or_else(ClipboardService::native),
        selection_reader: try_use_context().unwrap_or_else(SelectionReader::native),
    };
    let reconcile = use_target_reconciliation(&router);

    PassthroughBindings {
        input_error: input_error.into(),
        reconcile,
        focus_terminal: use_callback({
            let router = router.clone();
            move |()| router.focus_terminal()
        }),
        enter: use_callback({
            let mut router = router.clone();
            move |move_focus| router.enter(move_focus)
        }),
        exit_intentionally: use_callback({
            let mut router = router.clone();
            move |()| {
                if *input_mode.peek() == InputMode::PtyPassthrough {
                    router.exit_intentionally();
                }
            }
        }),
        paste_from_dom: TerminalPasteDispatcher {
            epoch: paste_epoch.into(),
            request: use_callback({
                let mut router = router.clone();
                move |(id, generation, epoch, request): (String, _, _, _)| {
                    router.route_dom_paste(&id, generation, epoch, request)
                }
            }),
        },
        paste_from_context_menu: use_callback({
            let mut router = router.clone();
            move |(id, generation): (String, u64)| {
                router.paste_from_clipboard(Some((&id, generation)))
            }
        }),
        keydown: use_callback({
            let mut router = router;
            move |event| router.route_key(event)
        }),
        mounted: use_callback(
            move |(ticket_id, generation, event): (_, _, MountedEvent)| {
                terminal_element.set(Some(TerminalMount {
                    ticket_id,
                    generation,
                    element: event.data(),
                }));
            },
        ),
    }
}

fn use_input_controller() -> Rc<RefCell<PtyInputController>> {
    let config = try_use_context::<PtyInputConfig>().unwrap_or_default();
    let input = use_hook(|| {
        Rc::new(RefCell::new(PtyInputController {
            config,
            active_target: None,
            worker: None,
            attempt_seq: 0,
            min_alert_seq: 0,
            error_seq: None,
        }))
    });
    use_drop({
        let input = Rc::clone(&input);
        move || input.borrow_mut().cancel()
    });
    input
}

fn use_target_reconciliation(router: &PassthroughRouter) -> Callback<()> {
    let reconcile = use_callback({
        let mut router = router.clone();
        move |()| router.reconcile()
    });
    let PassthroughRouter {
        fleet,
        inspected_ticket,
        drawer_view,
        input_mode,
        ..
    } = *router;
    use_effect(move || {
        fleet.project_snapshot.read();
        (fleet.connection_generation)();
        (fleet.daemon_connected)();
        inspected_ticket.read();
        drawer_view();
        input_mode();
        reconcile.call(());
    });
    use_effect({
        let mut router = router.clone();
        move || {
            inspected_ticket.read();
            (fleet.connection_generation)();
            router.clear_input_error();
        }
    });
    reconcile
}

pub fn canvas_mount_key(ticket_id: &str, connection_generation: u64) -> String {
    format!("{ticket_id}-{connection_generation}")
}

pub const DRAWER_TERMINAL_PANE_CLASS: &str =
    "relative flex min-h-0 min-w-0 flex-col overflow-hidden";
pub const DRAWER_TERMINAL_PASSTHROUGH_CLASS: &str =
    "relative flex min-h-0 min-w-0 flex-col overflow-hidden border border-emerald-500/30";
pub const DRAWER_STREAM_STATUS_CLASS: &str =
    "shrink-0 border-b border-zinc-800 bg-zinc-900/90 px-3 py-1.5 font-mono text-xs text-zinc-400";
pub const DRAWER_INPUT_ERROR_CLASS: &str = "shrink-0 border-b border-rose-500/30 bg-rose-500/15 px-3 py-1.5 font-mono text-xs text-rose-300";

#[component]
pub fn DrawerTerminalBody(
    ticket_id: String,
    connection_generation: u64,
    endpoint: OsString,
    mode: InputMode,
    view: DrawerView,
    daemon_connected: bool,
    snapshot: ReadSignal<Option<Vt100Snapshot>>,
    stream_status: ReadSignal<ViewportStreamStatus>,
    input_error: ReadSignal<Option<String>>,
    on_canvas_mounted: EventHandler<MountedEvent>,
    on_canvas_activate: EventHandler<()>,
    on_canvas_keydown: EventHandler<KeyboardEvent>,
    #[props(default)] paste_epoch: u64,
    #[props(default)] on_canvas_paste: Option<Callback<(u64, DomPasteRequest), DomPasteStatus>>,
    #[props(default)] on_canvas_context_paste: Option<EventHandler<()>>,
) -> Element {
    let active = mode == InputMode::PtyPassthrough;
    let pane_class = if active {
        DRAWER_TERMINAL_PASSTHROUGH_CLASS
    } else {
        DRAWER_TERMINAL_PANE_CLASS
    };
    // The generation advances on disconnect. Keep the offline canvas from
    // dispatching resize requests until the new control connection is ready.
    let endpoint = if daemon_connected {
        endpoint
    } else {
        OsString::new()
    };
    rsx! {
        if view != DrawerView::Diff {
            div {
                id: "drawer-terminal-pane",
                "data-passthrough-active": "{active}",
                class: "{pane_class}",
                if let Some(message) = stream_notice(daemon_connected, &stream_status.read()) {
                    div { id: "drawer-stream-status", role: "status", class: "{DRAWER_STREAM_STATUS_CLASS}", "{message}" }
                }
                if let Some(message) = &*input_error.read() {
                    div { id: "drawer-input-error", role: "alert", class: "{DRAWER_INPUT_ERROR_CLASS}", "{message}" }
                }
                div { class: "min-h-0 min-w-0 flex-1 overflow-hidden",
                    for canvas_key in [canvas_mount_key(&ticket_id, connection_generation)] {
                        Vt100TerminalCanvas {
                            key: "{canvas_key}",
                            snapshot,
                            ticket_id: ticket_id.clone(),
                            endpoint: endpoint.clone(),
                            on_mounted: Some(on_canvas_mounted),
                            on_click: Some(EventHandler::new(move |_| on_canvas_activate.call(()))),
                            on_focus: Some(EventHandler::new(move |_| on_canvas_activate.call(()))),
                            on_keydown: Some(on_canvas_keydown),
                            passthrough_active: active,
                            paste_epoch,
                            on_dom_paste: on_canvas_paste,
                            on_context_paste: on_canvas_context_paste,
                        }
                    }
                }
            }
        }
        if view != DrawerView::Terminal {
            DrawerDiffPane { view }
        }
    }
}
