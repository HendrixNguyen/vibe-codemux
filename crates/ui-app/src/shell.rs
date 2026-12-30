use std::{ffi::OsString, rc::Rc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use core_protocol::{KeybindingsLoadResult, LayoutConfig, TicketLane};
use dioxus::{core::queue_effect, prelude::*};

use crate::auth_lifecycle::{AuthActions, AuthState, use_auth_lifecycle, use_auth_state};
use crate::auth_modal::{AuthTerminalModal, HarnessSetupModal};
use crate::chrome::{InputMode, RepositoryLabel, StatusFooterBar, TopCommandHeader};
use crate::create_ticket::SubmitState;
use crate::daemon_launch::{DaemonLaunchConfig, launch_policy, use_daemon_launch};
use crate::drawer_footer::DrawerActionFooter;
use crate::fleet_state::{FleetUiState, control_endpoint, use_fleet_ui_state_inner};
use crate::inspection_drawer::{
    DrawerKeyAction, DrawerView, InspectionContext, InspectionDrawer, evaluate_drawer_key,
};
use crate::layout_split::{
    ActiveDrag, LayoutResizeSync, LayoutStorage, SPLIT_DRAGGING_CLASS, SplitHandle, SplitterKind,
    WorkspaceColumns, WorkspaceRightPanel, apply_splitter_drag, workspace_grid_style,
};
use crate::modal_router::{DRAWER_STREAM_STATUS_CLASS, DrawerTerminalBody, use_passthrough_router};
use crate::project_picker::ProjectPicker;
use crate::project_switch::{ProjectSwitchState, use_project_switch};
use crate::remove_modal::RemoveTicketModal;
use crate::remove_ticket::RemoveModalPhase;
use crate::spawn_modal::{ModalKeyAction, SpawnContext, SpawnTicketModal, evaluate_modal_key};
use crate::ticket_board::TicketBoard;
use crate::ticket_navigation::{
    TextInputFocus, handle_navigation_keydown, reconcile_selection, stop_activation_keydown,
};
use crate::ticket_row::{RowFocus, render_ticket_row};
use crate::viewport_stream::{ViewportStreamStatus, use_viewport_stream};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum BaseModal {
    #[default]
    None,
    SpawnTicket,
    HarnessSetup,
}

pub const WINDOW_TITLE: &str = "VibeCode-Mux";
pub const INITIAL_WINDOW_SIZE: (f64, f64) = (1440.0, 900.0);
pub const MIN_WINDOW_SIZE: (f64, f64) = (1024.0, 640.0);
pub const SHELL_CLASS: &str =
    "flex h-screen flex-col overflow-hidden bg-zinc-950 font-sans text-sm text-zinc-100";
pub const WORKSPACE_CLOSED_CLASS: &str =
    "relative grid min-h-0 min-w-0 flex-1 grid-cols-1 grid-rows-1 overflow-hidden outline-none";
pub const WORKSPACE_SPLIT_CLASS: &str =
    "relative grid min-h-0 min-w-0 flex-1 overflow-hidden outline-none workspace-split-2";
pub const WORKSPACE_THREE_PANE_CLASS: &str =
    "relative grid min-h-0 min-w-0 flex-1 overflow-hidden outline-none workspace-split-3";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlEndpoint(pub OsString);

pub const OPEN_PROJECT_CLASS: &str = "rounded-md border border-zinc-700 bg-zinc-900 px-3 py-1.5 text-xs font-semibold hover:bg-zinc-800 disabled:opacity-50";
pub const PROJECT_STATUS_CLASS: &str = "border-b border-zinc-800 px-4 py-2 text-xs";

fn creation_ready(revision: Option<u64>, switching: &ProjectSwitchState) -> bool {
    revision.is_some() && !switching.pending()
}

fn can_create_now(fleet: FleetUiState, switching: ReadSignal<ProjectSwitchState>) -> bool {
    *fleet.daemon_connected.peek()
        && creation_ready(fleet.peek_selected_revision(), &switching.peek())
}

pub fn styles() -> String {
    let inter = STANDARD.encode(include_bytes!("../assets/fonts/inter.woff2"));
    let jetbrains = STANDARD.encode(include_bytes!("../assets/fonts/jetbrains-mono.woff2"));
    let css = include_str!("../assets/fleet.css");

    format!(
        r#"<style>
        @font-face {{ font-family: Inter; font-weight: 100 900; font-display: swap;
            src: url(data:font/woff2;base64,{inter}) format("woff2"); }}
        @font-face {{ font-family: "JetBrains Mono"; font-weight: 100 800; font-display: swap;
            src: url(data:font/woff2;base64,{jetbrains}) format("woff2"); }}
        {css}
        </style>"#
    )
}

fn native_keybindings() -> KeybindingsLoadResult {
    #[cfg(feature = "desktop")]
    if try_consume_context::<dioxus::desktop::DesktopContext>().is_some()
        && let Some(home) = std::env::home_dir()
    {
        return core_protocol::load_keybindings(&home);
    }
    KeybindingsLoadResult::default()
}

#[component]
pub fn App() -> Element {
    let keybindings = use_hook(|| {
        Rc::new(try_consume_context::<KeybindingsLoadResult>().unwrap_or_else(native_keybindings))
    });
    use_context_provider(|| Rc::new(keybindings.config.terminal.clone()));
    let layout_storage =
        use_hook(|| try_consume_context::<LayoutStorage>().unwrap_or_else(LayoutStorage::native));
    let initial_layout = use_hook(|| Rc::new(layout_storage.load()));
    let mut layout_config = use_signal(|| initial_layout.config);
    let mut resize_sync = LayoutResizeSync(use_signal(|| 0_u64));
    use_context_provider(|| resize_sync);
    let mut workspace_width_px = use_signal(|| None::<f64>);
    let mut workspace_drag = use_signal(|| None::<ActiveDrag>);
    let commit_layout = use_callback({
        let layout_storage = layout_storage.clone();
        move |next: LayoutConfig| {
            let clamped = next.clamped();
            layout_config.set(clamped);
            let _ = layout_storage.save(clamped);
            resize_sync.trigger();
        }
    });
    let on_workspace_drag_start =
        use_callback(move |(splitter, event): (SplitterKind, PointerEvent)| {
            workspace_drag.set(Some(ActiveDrag {
                splitter,
                pointer_id: event.data().pointer_id(),
                start_client_pos: event.data().client_coordinates().x,
                start_config: *layout_config.peek(),
                container_extent_px: *workspace_width_px.peek(),
            }));
        });
    let right_panel_renderer = use_hook(|| try_consume_context::<WorkspaceRightPanel>());
    let endpoint = use_hook(|| {
        try_consume_context::<ControlEndpoint>()
            .map(|endpoint| endpoint.0)
            .unwrap_or_else(control_endpoint)
    });
    let config = use_hook(|| {
        try_consume_context::<DaemonLaunchConfig>().unwrap_or_else(DaemonLaunchConfig::native)
    });
    let policy = launch_policy(&endpoint, config.no_autostart.as_deref());
    let launch = use_daemon_launch(policy, config);
    let mut input_mode = use_signal(InputMode::default);
    use_context_provider(|| input_mode);
    let text_input_focused = use_signal(|| false);
    use_context_provider(|| TextInputFocus(text_input_focused));
    let mut submission = use_signal(SubmitState::default);
    let mut base_modal = use_signal(BaseModal::default);
    let mut auth = use_auth_state();
    let mut remove_modal_ticket = use_signal(|| None::<String>);
    let mut remove_phase = use_signal(|| RemoveModalPhase::Inspecting);
    let mut workspace_element = use_signal(|| None::<Rc<MountedData>>);
    let base_modal_element = use_signal(|| None::<Rc<MountedData>>);
    let mut inspected_ticket = use_signal(|| None::<String>);
    let focus_workspace = use_callback(move |()| {
        if let Some(element) = workspace_element.peek().clone() {
            spawn(async move {
                let _ = element.set_focus(true).await;
            });
        }
    });
    let close_modal = use_callback(move |()| {
        submission.set(SubmitState::Idle);
        base_modal.set(BaseModal::None);
        auth.start_error.set(None);
        remove_modal_ticket.set(None);
        remove_phase.set(RemoveModalPhase::Inspecting);
        if auth.overlay.peek().is_none() {
            input_mode.set(InputMode::Normal);
            focus_workspace.call(());
        }
    });
    let close_inspection = use_callback(move |()| {
        inspected_ticket.set(None);
        if *input_mode.peek() != InputMode::PtyPassthrough {
            focus_workspace.call(());
        }
    });
    let on_ticket_removed = use_callback(move |id: String| {
        if inspected_ticket.peek().as_ref() == Some(&id) {
            close_inspection.call(());
        }
        if remove_modal_ticket.peek().as_ref() == Some(&id)
            && !matches!(
                *remove_phase.peek(),
                RemoveModalPhase::Removing | RemoveModalPhase::Finished
            )
        {
            close_modal.call(());
        }
    });
    let fleet = use_fleet_ui_state_inner(endpoint.clone(), Some(launch), Some(on_ticket_removed));
    use_context_provider(|| fleet);
    let picker = try_use_context::<ProjectPicker>().unwrap_or_else(ProjectPicker::native);
    let switch = use_project_switch(fleet, endpoint.clone(), picker);
    let switching = switch.state;
    let snapshot = fleet.project_snapshot.read();
    let project = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.project.as_ref());
    let repository = project.map(RepositoryLabel::from_project);
    let revision = fleet.selected_project_revision();
    let generation = (fleet.connection_generation)();
    let recents = snapshot
        .as_ref()
        .map(|snapshot| snapshot.recent_projects.clone())
        .unwrap_or_default();
    let can_switch =
        fleet.project_ready() && !switching.read().pending() && input_mode() == InputMode::Normal;
    let unselected = fleet.project_ready() && project.is_none();
    let open_project = use_callback(move |()| {
        if *input_mode.peek() == InputMode::Normal {
            switch.open_picker.call(());
        }
    });
    let select_recent = use_callback(move |path: String| {
        if *input_mode.peek() == InputMode::Normal {
            switch.select_recent.call(path);
        }
    });
    let mut visible_tickets = use_signal(Vec::<String>::new);
    let mut selected_ticket = use_signal(|| None::<String>);
    let mut focused_row = use_signal(|| None::<String>);
    use_context_provider(|| RowFocus(focused_row));
    let mut drawer_view = use_signal(DrawerView::default);
    let can_navigate = use_memo(move || !visible_tickets.read().is_empty());

    let mut resume_epoch = use_signal(|| 0_u64);
    let viewport_generation =
        use_memo(move || (fleet.connection_generation)().wrapping_add(resume_epoch()));
    let viewport = use_viewport_stream(
        endpoint.clone(),
        inspected_ticket.into(),
        fleet.daemon_connected,
        viewport_generation.into(),
    );
    let mut last_inspected_live = use_signal(|| (None::<String>, 0_u64, false, false));
    use_effect(move || {
        let current_id = inspected_ticket();
        let current_gen = (fleet.connection_generation)();
        let connected = (fleet.daemon_connected)();
        let is_live = current_id.as_ref().is_some_and(|id| {
            fleet.tickets.read().get(id).is_some_and(|ticket| {
                !ticket.detached
                    && matches!(
                        ticket.lane,
                        TicketLane::Working { .. }
                            | TicketLane::NeedsYou { .. }
                            | TicketLane::InReview { .. }
                    )
            })
        });
        let (prev_id, prev_gen, was_live, was_connected) = last_inspected_live.peek().clone();
        if prev_id == current_id
            && prev_gen == current_gen
            && was_connected
            && connected
            && !was_live
            && is_live
        {
            let status = viewport.status.peek().clone();
            if matches!(
                status,
                ViewportStreamStatus::Closed | ViewportStreamStatus::Idle
            ) {
                *resume_epoch.write() += 1;
            }
        }
        if prev_id != current_id
            || prev_gen != current_gen
            || was_live != is_live
            || was_connected != connected
        {
            last_inspected_live.set((current_id, current_gen, is_live, connected));
        }
    });
    use_context_provider(|| InspectionContext {
        endpoint: endpoint.clone(),
        inspected_ticket: inspected_ticket.into(),
        view: drawer_view,
        snapshot: viewport.snapshot,
        stream_status: viewport.status,
    });

    let passthrough = use_passthrough_router(
        fleet,
        endpoint.clone(),
        input_mode,
        text_input_focused,
        inspected_ticket,
        drawer_view,
        focus_workspace,
    );
    use_context_provider(|| passthrough.paste_from_dom);
    let close_drawer = use_callback(move |()| {
        close_inspection.call(());
        passthrough.reconcile.call(());
    });
    let open_remove = use_callback(move |id: String| {
        if *input_mode.peek() != InputMode::ModalOpen && fleet.tickets.peek().contains_key(&id) {
            passthrough.exit_intentionally.call(());
            remove_modal_ticket.set(Some(id));
            input_mode.set(InputMode::ModalOpen);
            passthrough.reconcile.call(());
        }
    });
    let open_base_modal = use_callback(move |modal: BaseModal| {
        if *input_mode.peek() == InputMode::Normal && can_create_now(fleet, switching) {
            base_modal.set(modal);
            auth.start_error.set(None);
            input_mode.set(InputMode::ModalOpen);
            passthrough.reconcile.call(());
        }
    });
    let auth_opened = use_callback(move |()| {
        passthrough.exit_intentionally.call(());
        input_mode.set(InputMode::ModalOpen);
        passthrough.reconcile.call(());
    });
    let auth_closed = use_callback(move |()| {
        if *base_modal.peek() == BaseModal::None && remove_modal_ticket.peek().is_none() {
            input_mode.set(InputMode::Normal);
            focus_workspace.call(());
        } else if let Some(element) = base_modal_element.peek().clone() {
            queue_effect(move || {
                spawn(async move {
                    let _ = element.set_focus(true).await;
                });
            });
        }
    });
    let auth_actions = use_auth_lifecycle(
        auth,
        fleet,
        endpoint.clone(),
        use_callback(move |()| can_create_now(fleet, switching)),
        auth_opened,
        auth_closed,
    );
    let start_daemon = use_callback(move |()| {
        if policy.local
            && *input_mode.peek() == InputMode::Normal
            && !*fleet.daemon_connected.peek()
        {
            launch.start_manual.call(());
        }
    });
    let connected = (fleet.daemon_connected)();
    let inspected = inspected_ticket().map(|id| {
        let ticket = fleet.tickets.read().get(&id).cloned();
        (id, ticket)
    });
    let right_panel = right_panel_renderer.as_ref().and_then(|slot| {
        let id = inspected.as_ref().map(|(id, _)| id.as_str());
        (slot.0)(id)
    });
    let drawer_open = inspected.is_some();
    let has_right_panel = right_panel.is_some();
    let columns = match (drawer_open, has_right_panel) {
        (true, true) => WorkspaceColumns::ThreePane,
        (true, false) | (false, true) => WorkspaceColumns::TwoPane,
        (false, false) => WorkspaceColumns::Single,
    };
    let workspace_base_class = match columns {
        WorkspaceColumns::Single => WORKSPACE_CLOSED_CLASS,
        WorkspaceColumns::TwoPane => WORKSPACE_SPLIT_CLASS,
        WorkspaceColumns::ThreePane => WORKSPACE_THREE_PANE_CLASS,
    };
    let workspace_class = if workspace_drag().is_some() {
        format!("{workspace_base_class} {SPLIT_DRAGGING_CLASS}")
    } else {
        workspace_base_class.to_owned()
    };
    let workspace_style = workspace_grid_style(columns, layout_config().workspace);
    let can_create = connected && creation_ready(revision, &switching.read());
    let auth_open = auth.overlay.read().is_some();

    rsx! {
        div {
            class: "{SHELL_CLASS}",
            tabindex: "0",
            onpointermove: move |event: PointerEvent| {
                let Some(drag) = *workspace_drag.peek() else {
                    return;
                };
                if drag.pointer_id != event.data().pointer_id() {
                    return;
                }
                event.prevent_default();
                let next = apply_splitter_drag(drag, event.data().client_coordinates().x);
                layout_config.set(next);
            },
            onpointerup: move |event: PointerEvent| {
                let Some(drag) = *workspace_drag.peek() else {
                    return;
                };
                if drag.pointer_id != event.data().pointer_id() {
                    return;
                }
                workspace_drag.set(None);
                let final_config = apply_splitter_drag(drag, event.data().client_coordinates().x);
                if final_config != drag.start_config {
                    commit_layout.call(final_config);
                } else {
                    resize_sync.trigger();
                }
            },
            onpointercancel: move |event: PointerEvent| {
                let Some(drag) = *workspace_drag.peek() else {
                    return;
                };
                if drag.pointer_id != event.data().pointer_id() {
                    return;
                }
                workspace_drag.set(None);
                let current = layout_config.peek().clamped();
                if current != drag.start_config {
                    commit_layout.call(current);
                } else {
                    resize_sync.trigger();
                }
            },
            onkeydown: move |event: KeyboardEvent| {
                if auth.overlay.peek().is_some() {
                    return;
                }
                if passthrough.keydown.call(event.clone()) {
                    return;
                }
                let mode = *input_mode.peek();
                let in_text_input = *text_input_focused.peek();
                if !event.is_composing() && !event.is_auto_repeating() {
                    let submitting = matches!(*submission.peek(), SubmitState::Submitting)
                        || *remove_phase.peek() == RemoveModalPhase::Removing;
                    match evaluate_modal_key(
                        mode,
                        &event.key(),
                        event.modifiers(),
                        in_text_input,
                        can_create_now(fleet, switching),
                        submitting,
                    ) {
                        ModalKeyAction::Ignore => {}
                        ModalKeyAction::OpenModal => {
                            event.prevent_default();
                            open_base_modal.call(BaseModal::SpawnTicket);
                            return;
                        }
                        ModalKeyAction::CloseModal => {
                            event.prevent_default();
                            close_modal.call(());
                            return;
                        }
                    }
                    let action = evaluate_drawer_key(
                        mode,
                        &event.key(),
                        event.modifiers(),
                        in_text_input,
                        selected_ticket.peek().as_deref(),
                        inspected_ticket.peek().as_deref(),
                    );
                    match action {
                        DrawerKeyAction::Ignore => {}
                        DrawerKeyAction::Open(id) => {
                            event.prevent_default();
                            inspected_ticket.set(Some(id));
                            passthrough.reconcile.call(());
                            return;
                        }
                        DrawerKeyAction::Close => {
                            event.prevent_default();
                            close_drawer.call(());
                            return;
                        }
                    }
                }
                let visible = visible_tickets.peek();
                let current = selected_ticket.peek().clone();
                if handle_navigation_keydown(
                    &event,
                    &visible,
                    current.as_deref(),
                    selected_ticket,
                    mode,
                    in_text_input,
                ) {
                    focused_row.set(None);
                    if selected_ticket.peek().as_ref() != current.as_ref() {
                        focus_workspace.call(());
                    }
                }
            },
            TopCommandHeader {
                repository,
                connected,
                can_create: can_create && input_mode() == InputMode::Normal,
                can_switch,
                can_open_harness_setup: can_create && input_mode() == InputMode::Normal,
                on_open_harness_setup: Some(EventHandler::new(move |()| open_base_modal.call(BaseModal::HarnessSetup))),
                recent_projects: recents,
                on_open_project: Some(open_project),
                on_select_recent: Some(select_recent),
                on_new_ticket: Some(EventHandler::new(move |_| open_base_modal.call(BaseModal::SpawnTicket))),
                active_worktrees: (fleet.active_worktree_count)(),
                daemon_local: policy.local,
                daemon_launch: (launch.state)(),
                daemon_launcher_busy: (launch.launcher_busy)(),
                on_start_daemon: (policy.local && input_mode() == InputMode::Normal).then_some(start_daemon),
            }
            if unselected {
                div { class: "{PROJECT_STATUS_CLASS}",
                    button {
                        id: "open-project-empty",
                        class: "{OPEN_PROJECT_CLASS}",
                        r#type: "button",
                        disabled: !can_switch,
                        onkeydown: stop_activation_keydown,
                        onclick: move |_| open_project.call(()),
                        "Open Project"
                    }
                }
            }
            if let Some(message) = switching.read().status() {
                p { id: "project-switch-status", role: "status", class: "{PROJECT_STATUS_CLASS}", "{message}" }
            } else if let ProjectSwitchState::Failed { message } = &*switching.read() {
                p { id: "project-switch-error", role: "alert", class: "{PROJECT_STATUS_CLASS} text-red-300", "{message}" }
            }
            if keybindings.warning.is_some() || initial_layout.warning.is_some() {
                if let Some(message) = &keybindings.warning {
                    p {
                        id: "keybindings-config-warning",
                        class: DRAWER_STREAM_STATUS_CLASS,
                        role: "status",
                        "{message}"
                    }
                }
                if let Some(message) = &initial_layout.warning {
                    p {
                        id: "layout-config-warning",
                        class: DRAWER_STREAM_STATUS_CLASS,
                        role: "status",
                        "{message}"
                    }
                }
            }
            main {
                id: "workspace-shell",
                "inert": auth_open.then_some(""),
                aria_label: "Fleet workspace",
                class: "{workspace_class}",
                style: workspace_style,
                tabindex: "-1",
                onmounted: move |event: MountedEvent| {
                    let element = event.data();
                    workspace_element.set(Some(element.clone()));
                    focus_workspace.call(());
                    spawn(async move {
                        if let Ok(rect) = element.get_client_rect().await
                            && rect.width().is_finite()
                            && rect.width() > 0.0
                        {
                            workspace_width_px.set(Some(rect.width()));
                        }
                    });
                },
                onresize: move |event: ResizeEvent| {
                    let data = event.data();
                    if let Ok(size) = data
                        .get_content_box_size()
                        .or_else(|_| data.get_border_box_size())
                        && size.width.is_finite()
                        && size.width > 0.0
                    {
                        workspace_width_px.set(Some(size.width));
                    }
                },
                TicketBoard {
                    tickets: fleet.tickets,
                    selected_ticket,
                    on_select: move |id: String| {
                        selected_ticket.set(Some(id.clone()));
                        if inspected_ticket.peek().as_ref() != Some(&id) {
                            inspected_ticket.set(Some(id));
                            passthrough.reconcile.call(());
                        }
                    },
                    on_visible_change: move |ids: Vec<String>| {
                        reconcile_selection(&ids, selected_ticket);
                        if *visible_tickets.peek() != ids {
                            visible_tickets.set(ids);
                        }
                    },
                    render_row: Some(Callback::new(render_ticket_row)),
                }
                if columns != WorkspaceColumns::Single {
                    if columns == WorkspaceColumns::TwoPane {
                        SplitHandle {
                            kind: SplitterKind::WorkspaceTwoPane,
                            config: layout_config(),
                            container_extent_px: workspace_width_px(),
                            active: workspace_drag().is_some_and(|drag| drag.splitter == SplitterKind::WorkspaceTwoPane),
                            on_drag_start: on_workspace_drag_start,
                            on_key_commit: commit_layout,
                            on_reset: commit_layout,
                        }
                    }
                    if columns == WorkspaceColumns::ThreePane {
                        SplitHandle {
                            kind: SplitterKind::WorkspaceThreePaneLeft,
                            config: layout_config(),
                            container_extent_px: workspace_width_px(),
                            active: workspace_drag().is_some_and(|drag| drag.splitter == SplitterKind::WorkspaceThreePaneLeft),
                            on_drag_start: on_workspace_drag_start,
                            on_key_commit: commit_layout,
                            on_reset: commit_layout,
                        }
                    }
                    if let Some((ticket_id, ticket)) = inspected {
                        InspectionDrawer {
                            ticket: ticket.clone(),
                            ticket_id: ticket_id.clone(),
                            endpoint: endpoint.clone(),
                            mode: input_mode(),
                            snapshot: viewport.snapshot,
                            stream_status: viewport.status,
                            view: drawer_view(),
                            on_view_change: move |view| {
                                drawer_view.set(view);
                                passthrough.reconcile.call(());
                                if *input_mode.peek() == InputMode::PtyPassthrough {
                                    passthrough.focus_terminal.call(());
                                }
                            },
                            on_close: close_drawer,
                            daemon_connected: connected,
                            layout_config: Some(layout_config),
                            on_layout_commit: Some(commit_layout),
                            footer: Some(rsx! {
                                DrawerActionFooter {
                                    endpoint: endpoint.clone(),
                                    ticket_id: ticket_id.clone(),
                                    ticket,
                                    daemon_connected: connected,
                                    on_action_triggered: move |_| passthrough.exit_intentionally.call(()),
                                    on_resumed: Some(EventHandler::new(move |id: String| {
                                        if inspected_ticket.peek().as_deref() == Some(id.as_str()) {
                                            let current_gen = *fleet.connection_generation.peek();
                                            let connected = *fleet.daemon_connected.peek();
                                            last_inspected_live.set((
                                                Some(id),
                                                current_gen,
                                                true,
                                                connected,
                                            ));
                                            let status = viewport.status.peek().clone();
                                            if matches!(
                                                status,
                                                ViewportStreamStatus::Closed
                                                    | ViewportStreamStatus::Idle
                                            ) {
                                                *resume_epoch.write() += 1;
                                            }
                                        }
                                    })),
                                    on_request_remove: Some(open_remove),
                                }
                            }),
                            body: Some({
                                let canvas_ticket = ticket_id.clone();
                                let paste_ticket = ticket_id.clone();
                                let context_paste_ticket = ticket_id.clone();
                                rsx! {
                                    DrawerTerminalBody {
                                        ticket_id: ticket_id.clone(),
                                        connection_generation: generation,
                                        session_epoch: resume_epoch(),
                                        endpoint: endpoint.clone(),
                                        mode: input_mode(),
                                        view: drawer_view(),
                                        daemon_connected: connected,
                                        snapshot: viewport.snapshot,
                                        stream_status: viewport.status,
                                        input_error: passthrough.input_error,
                                        on_canvas_mounted: move |event| {
                                            passthrough.mounted.call((canvas_ticket.clone(), generation, event));
                                        },
                                        on_canvas_activate: move |()| passthrough.enter.call(false),
                                        paste_epoch: (passthrough.paste_from_dom.epoch)(),
                                        on_canvas_paste: Some(Callback::new(move |(epoch, request)| {
                                            passthrough.paste_from_dom.request.call((paste_ticket.clone(), generation, epoch, request))
                                        })),
                                        on_canvas_context_paste: Some(EventHandler::new(move |()| {
                                            passthrough.paste_from_context_menu.call((context_paste_ticket.clone(), generation));
                                        })),
                                        on_canvas_keydown: move |event| {
                                            if *input_mode.peek() == InputMode::PtyPassthrough {
                                                passthrough.keydown.call(event);
                                            }
                                        },
                                    }
                                }
                            }),
                        }
                    }
                    if columns == WorkspaceColumns::ThreePane {
                        SplitHandle {
                            kind: SplitterKind::WorkspaceThreePaneRight,
                            config: layout_config(),
                            container_extent_px: workspace_width_px(),
                            active: workspace_drag().is_some_and(|drag| drag.splitter == SplitterKind::WorkspaceThreePaneRight),
                            on_drag_start: on_workspace_drag_start,
                            on_key_commit: commit_layout,
                            on_reset: commit_layout,
                        }
                    }
                    if let Some(panel) = right_panel {
                        {panel}
                    }
                }
            }
            StatusFooterBar {
                mode: input_mode(),
                can_navigate: can_navigate(),
                can_create,
            }
            ModalOverlays {
                endpoint,
                fleet,
                base_modal: ReadSignal::from(base_modal),
                base_modal_element,
                remove_modal_ticket: ReadSignal::from(remove_modal_ticket),
                remove_phase,
                submission,
                auth,
                auth_actions,
                on_close: close_modal,
                on_removed: move |(id, keep_alert): (String, bool)| {
                    if inspected_ticket.peek().as_ref() == Some(&id) {
                        close_drawer.call(());
                    }
                    if !keep_alert {
                        close_modal.call(());
                    }
                },
                on_created: move |id| {
                    selected_ticket.set(Some(id));
                    close_modal.call(());
                },
            }
        }
    }
}

#[component]
fn ModalOverlays(
    endpoint: OsString,
    fleet: FleetUiState,
    base_modal: ReadSignal<BaseModal>,
    mut base_modal_element: Signal<Option<Rc<MountedData>>>,
    remove_modal_ticket: ReadSignal<Option<String>>,
    remove_phase: Signal<RemoveModalPhase>,
    submission: Signal<SubmitState>,
    auth: AuthState,
    auth_actions: AuthActions,
    on_close: EventHandler<()>,
    on_removed: EventHandler<(String, bool)>,
    on_created: EventHandler<String>,
) -> Element {
    let snapshot = fleet.project_snapshot.read();
    let project = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.project.as_ref());
    let revision = fleet.selected_project_revision();
    let generation = (fleet.connection_generation)();
    let fixture = try_use_context::<SpawnContext>();
    let fixture_identity = use_hook(|| Rc::new(std::cell::Cell::new(None)));
    if fixture.is_some()
        && fixture_identity.get().is_none()
        && let Some(revision) = revision
    {
        fixture_identity.set(Some((generation, revision)));
    }
    let spawn_context = fixture
        .filter(|_| {
            revision.is_some_and(|revision| fixture_identity.get() == Some((generation, revision)))
        })
        .or_else(|| project.map(SpawnContext::from_project))
        .unwrap_or_default();

    let overlay = (auth.overlay)();
    let auth_open = overlay.is_some();
    let starting_harness = (auth.starting)();
    let auth_busy = auth_open || starting_harness.is_some();

    rsx! {
        div {
            "inert": auth_open.then_some(""),
            tabindex: "-1",
            onmounted: move |event: MountedEvent| base_modal_element.set(Some(event.data())),
            if let Some(id) = remove_modal_ticket() {
                RemoveTicketModal {
                    key: "{id}",
                    endpoint: endpoint.clone(),
                    ticket_id: id,
                    connected: (fleet.daemon_connected)(),
                    phase: remove_phase,
                    on_close,
                    on_removed,
                }
            } else if base_modal() == BaseModal::SpawnTicket {
                SpawnTicketModal {
                    endpoint: endpoint.clone(),
                    fleet,
                    context: spawn_context,
                    project_revision: revision.unwrap_or_default(),
                    submission,
                    on_sign_in: Some(auth_actions.start),
                    auth_session_busy: auth_busy,
                    auth_start_error: (auth.start_error)(),
                    on_close,
                    on_created,
                }
            } else if base_modal() == BaseModal::HarnessSetup {
                HarnessSetupModal {
                    endpoint: endpoint.clone(),
                    fleet,
                    harnesses: project.map(|project| project.harnesses.clone()).unwrap_or_default(),
                    project_revision: revision.unwrap_or_default(),
                    auth_session_busy: auth_busy,
                    starting_harness,
                    start_error: (auth.start_error)(),
                    on_sign_in: auth_actions.start,
                    on_close,
                }
            }
        }
        if let Some(overlay) = overlay {
            AuthTerminalModal {
                key: "{overlay.generation}-{overlay.session.session_id}",
                endpoint,
                fleet,
                stopping: auth.stopping(&overlay),
                session: overlay.session,
                stop_error: auth.stop_error(),
                on_stop_and_close: auth_actions.stop,
                on_close_exited: auth_actions.dismiss,
            }
        }
    }
}
