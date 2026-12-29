use std::path::Path;
use std::process::Command;
use std::rc::Rc;

use core_protocol::ProjectInfo;

use dioxus::prelude::*;

use crate::daemon_launch::DaemonLaunchState;
use crate::ticket_navigation::stop_activation_keydown;

pub const TOP_HEADER_CLASS: &str =
    "flex h-12 shrink-0 items-center gap-3 border-b border-zinc-800 bg-zinc-900/90 px-4";
pub const STATUS_FOOTER_CLASS: &str = "flex h-7 shrink-0 items-center gap-4 border-t border-zinc-800 bg-zinc-900/90 px-4 text-xs text-zinc-400";
pub const FOOTER_MODE_CLASS: &str = "font-medium text-zinc-300";
pub const FOOTER_PASSTHROUGH_MODE_CLASS: &str = "rounded border border-emerald-500/30 bg-emerald-500/15 px-2 py-0.5 font-mono font-medium text-emerald-300";
pub const NEW_TICKET_BUTTON_CLASS: &str = "shrink-0 rounded-md bg-indigo-600 px-3 py-1.5 text-xs font-semibold text-white hover:bg-indigo-500 disabled:opacity-50";
pub const START_DAEMON_BUTTON_CLASS: &str = "shrink-0 rounded-md border border-zinc-700 bg-zinc-900 px-3 py-1.5 text-xs font-semibold hover:bg-zinc-800 focus-visible:ring-2 focus-visible:ring-indigo-500 disabled:opacity-50";
pub const DAEMON_STATUS_CLASS: &str = "shrink-0 border-b border-zinc-800 px-4 py-2 text-xs";
pub const DAEMON_ERROR_CLASS: &str = "text-red-300";
pub const PROJECT_TRIGGER_CLASS: &str =
    "flex min-w-0 items-center gap-2 rounded-md bg-zinc-800 px-2 py-1 text-xs disabled:opacity-50";
pub const PROJECT_MENU_CLASS: &str = "absolute left-0 top-full z-10 mt-2 w-80 max-w-[80vw] rounded-md border border-zinc-700 bg-zinc-900 p-1 shadow-xl";
pub const PROJECT_ACTION_CLASS: &str = "block w-full truncate rounded-md px-2 py-1 text-left text-xs hover:bg-zinc-800 focus:bg-zinc-800";
pub const CONNECTED_COLOR_CLASS: &str = "text-emerald-300";
pub const DISCONNECTED_COLOR_CLASS: &str = "text-zinc-400";

pub const CONNECTION_PILL_CLASS: &str =
    "flex shrink-0 items-center gap-2 rounded-md border border-zinc-800 px-2.5 py-1 text-xs";
pub const CONNECTION_DOT_CLASS: &str = "h-1.5 w-1.5 rounded-full bg-current";
pub const WORKTREE_COUNT_CLASS: &str = "border-l border-zinc-800 pl-2 tabular-nums text-zinc-300";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputMode {
    /// Global navigation (`j`/`k`) and ticket creation (`n`) hotkeys are active.
    #[default]
    Normal,
    /// A modal dialog holds focus and suppresses global board hotkeys.
    ModalOpen,
    /// The inspected terminal receives keystrokes instead of global shortcuts.
    PtyPassthrough,
}

impl InputMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal mode",
            Self::ModalOpen => "Modal open",
            Self::PtyPassthrough => "PASSTHROUGH PTY MODE",
        }
    }
}

pub fn footer_hints(
    mode: InputMode,
    can_navigate: bool,
    can_create: bool,
) -> Vec<(&'static str, &'static str)> {
    match mode {
        InputMode::Normal => {
            let mut hints = Vec::new();
            if can_navigate {
                hints.push(("j / k", "Navigate"));
            }
            if can_create {
                hints.push(("n", "New ticket"));
            }
            hints
        }
        InputMode::ModalOpen => vec![("Esc", "Close")],
        InputMode::PtyPassthrough => vec![("Ctrl+\\", "Exit"), ("Ctrl+Space", "Exit")],
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryLabel {
    name: String,
    branch: Option<String>,
}

impl RepositoryLabel {
    pub fn new(name: impl Into<String>, branch: Option<String>) -> Self {
        Self {
            name: name.into(),
            branch,
        }
    }

    pub fn from_project(project: &ProjectInfo) -> Self {
        Self::new(project.name.clone(), project.branch.clone())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    pub fn current() -> Option<Self> {
        Self::resolve(None)
    }

    pub fn from_dir(dir: &Path) -> Option<Self> {
        Self::resolve(Some(dir))
    }

    fn resolve(dir: Option<&Path>) -> Option<Self> {
        let root = git_output(dir, &["rev-parse", "--show-toplevel"])?;
        let name = Path::new(&root).file_name()?.to_string_lossy();
        let branch = git_output(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .or_else(|| git_output(dir, &["rev-parse", "--short", "HEAD"]));
        Some(Self::new(name, branch))
    }
}

pub(crate) fn git_output(dir: Option<&Path>, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.args(args).output().ok()?;
    let value = String::from_utf8(output.stdout).ok()?;
    let value = value.trim();
    (output.status.success() && !value.is_empty()).then(|| value.to_owned())
}

pub fn worktree_count_label(count: usize) -> String {
    if count == 1 {
        "1 worktree".into()
    } else {
        format!("{count} worktrees")
    }
}

#[component]
pub fn DaemonConnectionPill(connected: bool, active_worktrees: usize) -> Element {
    let (label, color) = if connected {
        ("Daemon connected", CONNECTED_COLOR_CLASS)
    } else {
        ("Daemon disconnected", DISCONNECTED_COLOR_CLASS)
    };
    rsx! {
        div { role: "status", class: "{CONNECTION_PILL_CLASS}",
            span { aria_hidden: "true", class: "{CONNECTION_DOT_CLASS} {color}" }
            span { class: "{color}", "{label}" }
            if connected {
                span { class: "{WORKTREE_COUNT_CLASS}", "{worktree_count_label(active_worktrees)}" }
            }
        }
    }
}

#[component]
pub fn TopCommandHeader(
    repository: Option<RepositoryLabel>,
    connected: bool,
    active_worktrees: usize,
    can_create: bool,
    can_switch: bool,
    recent_projects: Vec<String>,
    on_open_project: Option<EventHandler<()>>,
    on_select_recent: Option<EventHandler<String>>,
    on_new_ticket: Option<EventHandler<MouseEvent>>,
    daemon_local: bool,
    daemon_launch: DaemonLaunchState,
    #[props(default)] daemon_launcher_busy: bool,
    on_start_daemon: Option<EventHandler<()>>,
    #[props(default)] can_open_harness_setup: bool,
    #[props(default)] on_open_harness_setup: Option<EventHandler<()>>,
) -> Element {
    let button_label = "+ New Ticket";
    let new_ticket_handler = on_new_ticket.filter(|_| connected && can_create);
    let pending = daemon_launch.pending();
    let finishing = daemon_launcher_busy && !pending;
    let start_daemon_handler =
        on_start_daemon.filter(|_| !connected && daemon_local && !pending && !finishing);
    let start_label = if finishing {
        "Finishing…"
    } else if pending {
        "Starting…"
    } else {
        "Start Daemon"
    };
    rsx! {
        header { class: "{TOP_HEADER_CLASS}", onkeydown: stop_activation_keydown,
            div { class: "flex min-w-0 grow items-center gap-2",
                ProjectSwitcher {
                    repository,
                    recent_projects,
                    enabled: connected && can_switch,
                    on_open_project,
                    on_select_recent,
                }
            }
            if let Some(open) = on_open_harness_setup {
                button {
                    id: "open-harness-setup", r#type: "button", class: START_DAEMON_BUTTON_CLASS,
                    disabled: !connected || !can_open_harness_setup,
                    onclick: move |_| { if connected && can_open_harness_setup { open.call(()); } },
                    "Harness Setup"
                }
            }
            DaemonConnectionPill { connected, active_worktrees }
            if !connected && daemon_local {
                button {
                    id: "start-daemon",
                    r#type: "button",
                    class: "{START_DAEMON_BUTTON_CLASS}",
                    aria_label: "Start Daemon",
                    disabled: start_daemon_handler.is_none(),
                    onclick: move |_| {
                        if let Some(start) = start_daemon_handler {
                            start.call(());
                        }
                    },
                    "{start_label}"
                }
            }
            button {
                r#type: "button",
                class: "{NEW_TICKET_BUTTON_CLASS}",
                disabled: new_ticket_handler.is_none(),
                onclick: move |event| {
                    if let Some(open) = new_ticket_handler {
                        open.call(event);
                    }
                },
                "{button_label}"
            }
        }
        if !connected {
            DaemonRecoveryStatus { local: daemon_local, state: daemon_launch, finishing }
        }
    }
}

#[component]
fn DaemonRecoveryStatus(local: bool, state: DaemonLaunchState, finishing: bool) -> Element {
    if local && let DaemonLaunchState::Failed(error) = state {
        return rsx! {
            p { role: "alert", class: "{DAEMON_STATUS_CLASS} {DAEMON_ERROR_CLASS}", "{error.message()}" }
        };
    }
    let message = if !local {
        "Using a custom endpoint. Start the daemon for that endpoint separately."
    } else {
        match state {
            DaemonLaunchState::Starting => "Starting daemon…",
            DaemonLaunchState::WaitingForConnection => "Waiting for daemon connection…",
            _ if finishing => "Finishing the previous daemon launch…",
            _ => return rsx! {},
        }
    };
    rsx! {
        p { role: "status", aria_live: "polite", class: "{DAEMON_STATUS_CLASS} text-zinc-400", "{message}" }
    }
}

#[component]
fn ProjectSwitcher(
    repository: Option<RepositoryLabel>,
    recent_projects: Vec<String>,
    enabled: bool,
    on_open_project: Option<EventHandler<()>>,
    on_select_recent: Option<EventHandler<String>>,
) -> Element {
    let mut expanded = use_signal(|| false);
    let mut trigger = use_signal(|| None::<Rc<MountedData>>);
    let mut focus_generation = use_signal(|| 0_u64);
    let enabled = enabled && on_open_project.is_some();
    use_effect(use_reactive!(|enabled| {
        if !enabled {
            expanded.set(false);
        }
    }));
    let open = enabled && expanded();
    let name = repository
        .as_ref()
        .map_or("No repository", RepositoryLabel::name);
    let branch = repository.as_ref().and_then(RepositoryLabel::branch);

    rsx! {
        div {
            class: "relative min-w-0",
            onkeydown: move |event: KeyboardEvent| {
                if *expanded.peek() && event.key() == Key::Escape {
                    event.stop_propagation();
                    event.prevent_default();
                    expanded.set(false);
                    let trigger = trigger.peek().clone();
                    spawn(async move {
                        if let Some(trigger) = trigger {
                            let _ = trigger.set_focus(true).await;
                        }
                    });
                }
            },
            button {
                id: "project-switcher",
                r#type: "button",
                class: "{PROJECT_TRIGGER_CLASS}",
                aria_expanded: if open { "true" } else { "false" },
                aria_controls: "project-menu",
                disabled: !enabled,
                onmounted: move |event| trigger.set(Some(event.data())),
                onclick: move |_| {
                    if enabled {
                        expanded.toggle();
                    }
                },
                span { class: "truncate", title: "{name}", "{name}" }
                if let Some(branch) = branch {
                    span { aria_hidden: "true", "/" }
                    span { class: "truncate font-mono", title: "{branch}", "{branch}" }
                }
            }
            if open {
                div {
                    id: "project-menu",
                    role: "group",
                    aria_label: "Projects",
                    class: "{PROJECT_MENU_CLASS}",
                    onfocusin: move |_| *focus_generation.write() += 1,
                    onfocusout: move |_| {
                        let generation = *focus_generation.peek();
                        let trigger = trigger.peek().clone();
                        spawn(async move {
                            // The renderer round trip lets a sibling action receive focus first.
                            if let Some(trigger) = trigger {
                                let _ = trigger.get_client_rect().await;
                            }
                            if *focus_generation.peek() == generation {
                                expanded.set(false);
                            }
                        });
                    },
                    button {
                        id: "open-project",
                        r#type: "button",
                        class: "{PROJECT_ACTION_CLASS}",
                        onmounted: move |event| async move { let _ = event.set_focus(true).await; },
                        onclick: move |_| {
                            expanded.set(false);
                            if let Some(open) = on_open_project {
                                open.call(());
                            }
                        },
                        "Open Project…"
                    }
                    for (index, path) in recent_projects.into_iter().enumerate() {
                        button {
                            key: "{path}",
                            id: "recent-project-{index}",
                            r#type: "button",
                            class: "{PROJECT_ACTION_CLASS}",
                            title: "{path}",
                            onclick: {
                                let path = path.clone();
                                move |_| {
                                    expanded.set(false);
                                    if let Some(select) = on_select_recent {
                                        select.call(path.clone());
                                    }
                                }
                            },
                            "{path}"
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn StatusFooterBar(mode: InputMode, can_navigate: bool, can_create: bool) -> Element {
    let mode_class = match mode {
        InputMode::PtyPassthrough => FOOTER_PASSTHROUGH_MODE_CLASS,
        _ => FOOTER_MODE_CLASS,
    };
    rsx! {
        footer { class: "{STATUS_FOOTER_CLASS}",
            span { class: "{mode_class}", "{mode.label()}" }
            for (keys, action) in footer_hints(mode, can_navigate, can_create) {
                span {
                    kbd { class: "font-mono", "{keys}" }
                    " {action}"
                }
            }
        }
    }
}
