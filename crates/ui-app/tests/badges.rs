mod support;

use std::collections::HashSet;

use core_protocol::{AuthReadiness, TicketLane};
use dioxus::core::{AttributeValue, Mutation};
use dioxus::prelude::*;
use ui_app::badges::{
    AUTH_STATUS_DOT, AUTH_STATUS_RING, AUTH_UNKNOWN_COLOR, AuthReadinessBadge, BADGE, HarnessPill,
    Indicator, LaneBadge, LaneBadgeKind, NEUTRAL, auth_readiness_style, harness_style,
};

use LaneBadgeKind::{Failed, InReview, Merged, NeedsYou, ReadyToMerge, Working};
use support::render;

const HARNESS_TOKENS: [(&str, &str, &str); 6] = [
    (
        "claude-code",
        "Claude Code",
        "bg-orange-500/15 text-orange-300 border-orange-500/30",
    ),
    (
        "codex",
        "Codex CLI",
        "bg-emerald-500/15 text-emerald-300 border-emerald-500/30",
    ),
    (
        "gemini-cli",
        "Gemini CLI",
        "bg-blue-500/15 text-blue-300 border-blue-500/30",
    ),
    (
        "kilo-code",
        "Kilo Code",
        "bg-violet-500/15 text-violet-300 border-violet-500/30",
    ),
    ("opencode", "OpenCode", NEUTRAL),
    ("aider", "aider", NEUTRAL),
];

#[test]
fn lane_kind_maps_every_ticket_lane() {
    let cases = [
        (
            TicketLane::NeedsYou {
                reason: "Approval required".into(),
                prompt_id: Some("prompt-1".into()),
                pending_command: Some("cargo test".into()),
            },
            NeedsYou,
        ),
        (
            TicketLane::InReview {
                verifier: "qa".into(),
                attempt: 2,
            },
            InReview,
        ),
        (
            TicketLane::Working {
                activity_summary: None,
            },
            Working,
        ),
        (TicketLane::ReadyToMerge, ReadyToMerge),
        (
            TicketLane::Failed {
                error: "Verification failed".into(),
            },
            Failed,
        ),
        (TicketLane::Merged, Merged),
    ];

    for (lane, kind) in cases {
        assert_eq!(LaneBadgeKind::from(&lane), kind, "{lane:?}");
    }
}

#[test]
fn lane_tokens_match_prototype() {
    let pulse = Indicator::Dot("h-2 w-2 rounded-full bg-current motion-safe:animate-pulse");
    let spin = Indicator::Dot(
        "h-2.5 w-2.5 rounded-full border border-current border-r-transparent motion-safe:animate-spin",
    );
    let checkmark = Indicator::Glyph("✓");
    let expected = [
        (
            NeedsYou,
            "Needs You",
            "bg-amber-500/15 text-amber-400 border-amber-500/30",
            pulse,
        ),
        (
            InReview,
            "In Review",
            "bg-purple-500/15 text-purple-300 border-purple-500/30",
            spin,
        ),
        (
            Working,
            "Working",
            "bg-cyan-500/15 text-cyan-300 border-cyan-500/30",
            pulse,
        ),
        (
            ReadyToMerge,
            "Ready to Merge",
            "bg-emerald-500/15 text-emerald-400 border-emerald-500/30",
            checkmark,
        ),
        (
            Failed,
            "Failed",
            "bg-rose-500/15 text-rose-300 border-rose-500/30",
            Indicator::Glyph("⚠"),
        ),
        (Merged, "Merged", NEUTRAL, checkmark),
    ];

    assert_eq!(
        LaneBadgeKind::ALL.map(|kind| (kind, kind.label(), kind.color(), kind.indicator())),
        expected,
    );
}

#[test]
fn lane_badge_renders_tokens_for_every_kind() {
    for kind in LaneBadgeKind::ALL {
        let (classes, mut texts) = render(VirtualDom::new_with_props(
            |kind: LaneBadgeKind| rsx! { LaneBadge { kind } },
            kind,
        ));
        let badge_class = format!("{BADGE} {}", kind.color());
        let mut expected_classes = vec![badge_class.as_str()];
        let mut expected_texts = vec![kind.label()];
        match kind.indicator() {
            Indicator::Dot(class) => expected_classes.push(class),
            Indicator::Glyph(glyph) => expected_texts.push(glyph),
        }
        texts.sort_unstable();
        expected_texts.sort_unstable();
        assert_eq!(classes, expected_classes, "{kind:?}");
        assert_eq!(texts, expected_texts, "{kind:?}");
    }
}

#[test]
fn harness_tokens_match_prototype() {
    for (id, label, color) in HARNESS_TOKENS {
        assert_eq!(harness_style(id), (label, color), "{id}");
    }
}

#[test]
fn harness_pill_renders_tokens_and_fallback() {
    for (id, label, color) in HARNESS_TOKENS {
        let (classes, texts) = render(VirtualDom::new_with_props(
            |harness_id: String| rsx! { HarnessPill { harness_id } },
            id.to_owned(),
        ));
        assert_eq!(classes, [format!("{BADGE} {color}")], "{id}");
        assert_eq!(texts, [label], "{id}");
    }
}

#[test]
fn neutral_and_pulse_tokens_are_shared() {
    assert_eq!(NEUTRAL, "bg-zinc-700/40 text-zinc-200 border-zinc-600/40");
    assert_eq!(Merged.color(), NEUTRAL);
    assert_eq!(harness_style("opencode").1, NEUTRAL);
    assert_eq!(harness_style("aider").1, NEUTRAL);

    let colors = HashSet::from(LaneBadgeKind::ALL.map(LaneBadgeKind::color));
    assert_eq!(colors.len(), LaneBadgeKind::ALL.len());
    assert!(matches!(NeedsYou.indicator(), Indicator::Dot(_)));
    assert_eq!(NeedsYou.indicator(), Working.indicator());
}

#[test]
fn auth_readiness_badges_render_labels_colors_and_wire_names() {
    for (state, label, color, wire) in [
        (
            AuthReadiness::NotInstalled,
            "Not installed",
            Failed.color(),
            "not_installed",
        ),
        (
            AuthReadiness::NotSignedIn,
            "Not signed in",
            NeedsYou.color(),
            "not_signed_in",
        ),
        (AuthReadiness::Ready, "Ready", ReadyToMerge.color(), "ready"),
        (
            AuthReadiness::Unknown,
            "Auth unknown",
            AUTH_UNKNOWN_COLOR,
            "unknown",
        ),
    ] {
        assert_eq!(auth_readiness_style(state), (label, color));
        let mut dom = VirtualDom::new_with_props(
            |readiness: AuthReadiness| rsx! { AuthReadinessBadge { readiness } },
            state,
        );
        let edits = dom.rebuild_to_vec().edits;
        fn has_static_attr(
            vnode: &dioxus::core::VNode,
            dom: &VirtualDom,
            key: &str,
            expected: &str,
        ) -> bool {
            fn walk_node(
                node: &dioxus::core::TemplateNode,
                vnode: &dioxus::core::VNode,
                dom: &VirtualDom,
                key: &str,
                expected: &str,
            ) -> bool {
                match node {
                    dioxus::core::TemplateNode::Element {
                        attrs, children, ..
                    } => {
                        attrs.iter().any(|attr| {
                            matches!(
                                attr,
                                dioxus::core::TemplateAttribute::Static { name, value, .. }
                                    if *name == key && *value == expected
                            )
                        }) || children
                            .iter()
                            .any(|child| walk_node(child, vnode, dom, key, expected))
                    }
                    dioxus::core::TemplateNode::Dynamic { id } => match &vnode.dynamic_nodes[*id] {
                        dioxus::core::DynamicNode::Component(comp) => {
                            comp.mounted_scope(*id, vnode, dom).is_some_and(|scope| {
                                has_static_attr(scope.root_node(), dom, key, expected)
                            })
                        }
                        dioxus::core::DynamicNode::Fragment(children) => children
                            .iter()
                            .any(|child| has_static_attr(child, dom, key, expected)),
                        _ => false,
                    },
                    dioxus::core::TemplateNode::Text { .. } => false,
                }
            }
            vnode
                .template
                .roots
                .iter()
                .any(|node| walk_node(node, vnode, dom, key, expected))
        }
        assert!(
            edits.iter().any(|edit| matches!(
                edit, Mutation::SetAttribute {
                    name: "role", value: AttributeValue::Text(value), ..
                } if value == "img"
            )) || has_static_attr(dom.base_scope().root_node(), &dom, "role", "img"),
            "{state:?}: expected role=img"
        );
        for (attr, expected) in [
            ("aria-label", label),
            ("title", label),
            ("data-auth-readiness", wire),
        ] {
            assert!(
                edits.iter().any(|edit| matches!(
                    edit, Mutation::SetAttribute {
                        name, value: AttributeValue::Text(value), ..
                    } if *name == attr && value == expected
                )),
                "{state:?}: expected {attr}={expected}"
            );
        }
        let (classes, texts) = support::render_edits(edits);
        assert_eq!(
            classes,
            [
                format!("{AUTH_STATUS_RING} {color}"),
                AUTH_STATUS_DOT.into()
            ],
            "{state:?}"
        );
        assert!(texts.is_empty(), "{state:?}: unexpected text {texts:?}");
    }
}
