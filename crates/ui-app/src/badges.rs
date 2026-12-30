use core_protocol::{AuthReadiness, TicketLane};
use dioxus::prelude::*;

pub const BADGE: &str = "inline-flex items-center gap-1.5 whitespace-nowrap rounded-md border px-2 py-0.5 text-xs font-medium";
pub const NEUTRAL: &str = "bg-zinc-700/40 text-zinc-200 border-zinc-600/40";
pub const DETACHED_BADGE_LABEL: &str = "Detached";
pub const DETACHED_BADGE_COLOR: &str = "bg-amber-500/15 text-amber-300 border-amber-500/40";
pub const DETACHED_DOT: &str = AUTH_STATUS_DOT;
pub const AUTH_STATUS_RING: &str =
    "inline-flex items-center justify-center rounded-full border p-1";
pub const AUTH_STATUS_DOT: &str = "h-2 w-2 rounded-full bg-current";
pub const AUTH_UNKNOWN_COLOR: &str = "bg-zinc-700/40 text-zinc-400 border-zinc-600/40";
pub const FAILED_TEXT: &str = "text-rose-300";
pub const DIFF_ADDED_TEXT: &str = "text-emerald-300";
pub const DIFF_REMOVED_TEXT: &str = FAILED_TEXT;
const PULSE_DOT: &str = "h-2 w-2 rounded-full bg-current motion-safe:animate-pulse";
const SPIN_RING: &str =
    "h-2.5 w-2.5 rounded-full border border-current border-r-transparent motion-safe:animate-spin";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneBadgeKind {
    NeedsYou,
    InReview,
    Working,
    ReadyToMerge,
    Failed,
    Merged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Indicator {
    Dot(&'static str),
    Glyph(&'static str),
}

impl LaneBadgeKind {
    /// Lanes in display priority order.
    pub const ALL: [Self; 6] = [
        Self::NeedsYou,
        Self::InReview,
        Self::Working,
        Self::ReadyToMerge,
        Self::Failed,
        Self::Merged,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs You",
            Self::InReview => "In Review",
            Self::Working => "Working",
            Self::ReadyToMerge => "Ready to Merge",
            Self::Failed => "Failed",
            Self::Merged => "Merged",
        }
    }

    pub const fn color(self) -> &'static str {
        match self {
            Self::NeedsYou => "bg-amber-500/15 text-amber-400 border-amber-500/30",
            Self::InReview => "bg-purple-500/15 text-purple-300 border-purple-500/30",
            Self::Working => "bg-cyan-500/15 text-cyan-300 border-cyan-500/30",
            Self::ReadyToMerge => "bg-emerald-500/15 text-emerald-400 border-emerald-500/30",
            Self::Failed => "bg-rose-500/15 text-rose-300 border-rose-500/30",
            Self::Merged => NEUTRAL,
        }
    }

    pub const fn indicator(self) -> Indicator {
        match self {
            Self::NeedsYou | Self::Working => Indicator::Dot(PULSE_DOT),
            Self::InReview => Indicator::Dot(SPIN_RING),
            Self::ReadyToMerge | Self::Merged => Indicator::Glyph("✓"),
            Self::Failed => Indicator::Glyph("⚠"),
        }
    }
}

impl From<&TicketLane> for LaneBadgeKind {
    fn from(lane: &TicketLane) -> Self {
        match lane {
            TicketLane::NeedsYou { .. } => Self::NeedsYou,
            TicketLane::InReview { .. } => Self::InReview,
            TicketLane::Working { .. } => Self::Working,
            TicketLane::ReadyToMerge => Self::ReadyToMerge,
            TicketLane::Failed { .. } => Self::Failed,
            TicketLane::Merged => Self::Merged,
        }
    }
}

#[component]
pub fn LaneBadge(kind: LaneBadgeKind) -> Element {
    let label = kind.label();
    let color = kind.color();
    let indicator = match kind.indicator() {
        Indicator::Dot(class) => rsx! { span { class: "{class}" } },
        Indicator::Glyph(glyph) => rsx! { span { "{glyph}" } },
    };
    rsx! {
        span { class: "{BADGE} {color}",
            span { aria_hidden: "true", class: "inline-flex items-center", {indicator} }
            "{label}"
        }
    }
}

#[component]
pub fn DetachedBadge() -> Element {
    rsx! {
        span {
            class: "{BADGE} {DETACHED_BADGE_COLOR}",
            "data-detached": "true",
            span { aria_hidden: "true", class: "inline-flex items-center",
                span { class: "{DETACHED_DOT}" }
            }
            "{DETACHED_BADGE_LABEL}"
        }
    }
}

#[component]
pub fn TicketStatusBadge(lane: TicketLane, detached: bool) -> Element {
    if detached {
        rsx! { DetachedBadge {} }
    } else {
        rsx! { LaneBadge { kind: LaneBadgeKind::from(&lane) } }
    }
}

/// Label and color classes for a harness auth readiness status dot.
pub fn auth_readiness_style(readiness: AuthReadiness) -> (&'static str, &'static str) {
    match readiness {
        AuthReadiness::NotInstalled => ("Not installed", LaneBadgeKind::Failed.color()),
        AuthReadiness::NotSignedIn => ("Not signed in", LaneBadgeKind::NeedsYou.color()),
        AuthReadiness::Ready => ("Ready", LaneBadgeKind::ReadyToMerge.color()),
        AuthReadiness::Unknown => ("Auth unknown", AUTH_UNKNOWN_COLOR),
    }
}

#[component]
pub fn AuthReadinessBadge(readiness: AuthReadiness) -> Element {
    let (label, color) = auth_readiness_style(readiness);
    let wire_name = match readiness {
        AuthReadiness::NotInstalled => "not_installed",
        AuthReadiness::NotSignedIn => "not_signed_in",
        AuthReadiness::Ready => "ready",
        AuthReadiness::Unknown => "unknown",
    };
    rsx! {
        span {
            class: "{AUTH_STATUS_RING} {color}",
            role: "img",
            aria_label: "{label}",
            title: "{label}",
            "data-auth-readiness": wire_name,
            span { aria_hidden: "true", class: "{AUTH_STATUS_DOT}" }
        }
    }
}

/// Returns the label and color classes, using the raw ID for unknown harnesses.
pub fn harness_style(harness_id: &str) -> (&str, &'static str) {
    match harness_id {
        "claude-code" => (
            "Claude Code",
            "bg-orange-500/15 text-orange-300 border-orange-500/30",
        ),
        "codex" => (
            "Codex CLI",
            "bg-emerald-500/15 text-emerald-300 border-emerald-500/30",
        ),
        "gemini-cli" => (
            "Gemini CLI",
            "bg-blue-500/15 text-blue-300 border-blue-500/30",
        ),
        "kilo-code" => (
            "Kilo Code",
            "bg-violet-500/15 text-violet-300 border-violet-500/30",
        ),
        "opencode" => ("OpenCode", NEUTRAL),
        other => (other, NEUTRAL),
    }
}

#[component]
pub fn HarnessPill(harness_id: String) -> Element {
    let (label, color) = harness_style(&harness_id);
    rsx! { span { class: "{BADGE} {color}", "{label}" } }
}
