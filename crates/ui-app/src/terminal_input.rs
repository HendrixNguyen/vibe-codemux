use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
    rc::Rc,
};

use core_protocol::RequestError;
use dioxus::{core::Task, prelude::*};

use crate::{
    clipboard::{ClipboardError, ClipboardService, SelectionReader},
    pty_input::{
        MAX_PTY_INPUT_BYTES, PtyInputConfig, PtyInputDispatcher, PtyInputError, PtyTargetKind,
        normalize_and_chunk_paste,
    },
    terminal_canvas::{DomPasteRequest, DomPasteStatus},
};

#[derive(Debug, PartialEq, Eq)]
pub enum DispatchErrorPolicy {
    KeepPassthrough(String),
    ExitPassthrough(String),
}

pub fn classify_dispatch_error(error: PtyInputError) -> DispatchErrorPolicy {
    let message = error.to_string();
    if is_terminal_error(&error) {
        DispatchErrorPolicy::ExitPassthrough(message)
    } else {
        DispatchErrorPolicy::KeepPassthrough(message)
    }
}

fn is_terminal_error(error: &PtyInputError) -> bool {
    !matches!(
        error,
        PtyInputError::QueueFull
            | PtyInputError::Rejected(RequestError::Busy | RequestError::InvalidRequest)
    )
}

#[derive(PartialEq, Eq)]
pub(crate) struct PtyInputTarget {
    endpoint: OsString,
    pub(crate) ticket_id: String,
    pub(crate) connection_generation: u64,
}

pub(crate) struct InputWorker {
    pub(crate) target: PtyInputTarget,
    dispatcher: PtyInputDispatcher,
    pub(crate) monitor: Option<Task>,
    needs_flush: bool,
    accepted_seq: u64,
    pub(crate) draining: bool,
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

pub(crate) struct PtyInputController {
    config: PtyInputConfig,
    kind: PtyTargetKind,
    pub(crate) active_target: Option<(String, u64)>,
    pub(crate) worker: Option<InputWorker>,
    pub(crate) attempt_seq: u64,
    pub(crate) min_alert_seq: u64,
    pub(crate) error_seq: Option<u64>,
}

impl PtyInputController {
    pub(crate) fn cancel(&mut self) {
        self.active_target = None;
        self.drop_worker();
    }

    pub(crate) fn drop_worker(&mut self) {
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
            let create = match self.kind {
                PtyTargetKind::Ticket => PtyInputDispatcher::with_config,
                PtyTargetKind::AuthSession => PtyInputDispatcher::for_auth_session,
            };
            let dispatcher = create(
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

    pub(crate) fn send(
        shared: &Rc<RefCell<Self>>,
        endpoint: &OsStr,
        chunks: impl IntoIterator<Item = Vec<u8>>,
        mut report: impl FnMut(u64, Result<(), PtyInputError>) + Clone + 'static,
    ) {
        let mut chunks = chunks.into_iter().peekable();
        if chunks.peek().is_none() {
            return;
        }
        let (seq, result) = {
            let mut input = shared.borrow_mut();
            let Some((ticket_id, connection_generation)) = input.active_target.clone() else {
                return;
            };
            let target = PtyInputTarget {
                endpoint: endpoint.to_owned(),
                ticket_id,
                connection_generation,
            };
            let mut seq = input.attempt_seq;
            let result = match input.worker_for(target) {
                Ok(worker) => {
                    let result = worker.admit_chunks(chunks, &mut seq);
                    if worker.needs_flush && worker.monitor.is_none() {
                        worker.monitor = Some(spawn(Self::monitor_delivery(
                            Rc::clone(shared),
                            report.clone(),
                        )));
                    }
                    result
                }
                Err(error) => {
                    seq += 1;
                    Err(error)
                }
            };
            input.attempt_seq = seq;
            if result.as_ref().is_err_and(is_terminal_error) {
                input.drop_worker();
            }
            (seq, result)
        };
        if let Err(error) = result {
            report(seq, Err(error));
        }
    }

    async fn monitor_delivery(
        shared: Rc<RefCell<Self>>,
        mut report: impl FnMut(u64, Result<(), PtyInputError>),
    ) {
        loop {
            let (seq, flush) = {
                let mut input = shared.borrow_mut();
                let worker = input.worker.as_mut().expect("monitor owns a live target");
                worker.needs_flush = false;
                (worker.accepted_seq, worker.dispatcher.flush_future())
            };
            let result = flush.await;
            let failed = result.as_ref().is_err_and(is_terminal_error);
            let again = {
                let mut input = shared.borrow_mut();
                let worker = input.worker.as_mut().expect("monitor owns a live target");
                let again = worker.needs_flush && !failed;
                if !again {
                    // Detach the running task before cleanup so it never cancels itself.
                    worker.monitor = None;
                    if failed || worker.draining {
                        input.drop_worker();
                    }
                }
                again
            };
            report(seq, result);
            if !again {
                return;
            }
        }
    }
}

pub(crate) fn use_input_controller(kind: PtyTargetKind) -> Rc<RefCell<PtyInputController>> {
    let config = try_use_context::<PtyInputConfig>().unwrap_or_default();
    let input = use_hook(|| {
        Rc::new(RefCell::new(PtyInputController {
            config,
            kind,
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

pub(crate) fn clipboard_paste(
    clipboard: &ClipboardService,
) -> Result<Vec<Vec<u8>>, ClipboardError> {
    Ok(clipboard
        .read_text()?
        .as_deref()
        .map(paste_chunks)
        .unwrap_or_default())
}

pub(crate) async fn copy_terminal_selection(
    clipboard: &ClipboardService,
    selection: &SelectionReader,
    mut active: impl FnMut() -> bool,
) -> Result<(), ClipboardError> {
    if active()
        && let Some(text) = selection.read_selection().await
        && !text.is_empty()
        && active()
    {
        clipboard.write_text(&text)?;
    }
    Ok(())
}

pub(crate) fn deliver_dom_paste(
    request: DomPasteRequest,
    deliver: impl FnOnce(Result<Vec<Vec<u8>>, String>),
) -> DomPasteStatus {
    match request {
        DomPasteRequest::Payload(bytes) => match std::str::from_utf8(&bytes) {
            Ok(text) if !text.is_empty() => deliver(Ok(paste_chunks(text))),
            _ => return DomPasteStatus::Invalid,
        },
        DomPasteRequest::DeliveryFailed => {
            deliver(Err("Terminal paste could not be delivered.".into()));
        }
    }
    DomPasteStatus::Accepted
}

fn paste_chunks(text: &str) -> Vec<Vec<u8>> {
    normalize_and_chunk_paste(text, MAX_PTY_INPUT_BYTES)
}
