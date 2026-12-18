use ui_app::launch_env::{merge_no_proxy, plan_launch_env};

const LOOPBACK: &str = "127.0.0.1,localhost";
const DMABUF: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";

fn plan(is_linux: bool, env: &[(&str, &str)]) -> Vec<(&'static str, String)> {
    plan_launch_env(is_linux, |key| {
        env.iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| (*value).to_owned())
    })
}

#[test]
fn merge_no_proxy_trims_and_keeps_first_occurrence() {
    for empty in [None, Some(""), Some(" ,  , ")] {
        assert_eq!(merge_no_proxy(empty), LOOPBACK);
    }
    assert_eq!(
        merge_no_proxy(Some("example.com, .corp.local")),
        "example.com,.corp.local,127.0.0.1,localhost"
    );
    assert_eq!(
        merge_no_proxy(Some("LOCALHOST, .corp.local , 127.0.0.1, , .CORP.LOCAL")),
        "LOCALHOST,.corp.local,127.0.0.1"
    );
}

#[test]
fn plan_no_proxy_copies_missing_defaults_and_preserves_distinct_values() {
    let both = |upper: &str, lower: &str| {
        [
            ("NO_PROXY", upper.to_owned()),
            ("no_proxy", lower.to_owned()),
        ]
    };
    assert_eq!(plan(false, &[]), both(LOOPBACK, LOOPBACK));
    let merged = "corp.internal,127.0.0.1,localhost";
    for env in [
        &[("NO_PROXY", "corp.internal")][..],
        &[("no_proxy", "corp.internal")],
        &[("NO_PROXY", "corp.internal"), ("no_proxy", " \t")],
    ] {
        assert_eq!(plan(false, env), both(merged, merged));
    }
    assert_eq!(
        plan(false, &[("NO_PROXY", "a.local"), ("no_proxy", "b.local")]),
        both("a.local,127.0.0.1,localhost", "b.local,127.0.0.1,localhost")
    );
    assert!(plan(false, &[("NO_PROXY", LOOPBACK), ("no_proxy", LOOPBACK)]).is_empty());
}

#[test]
fn wayland_sets_dmabuf_guard() {
    for env in [
        &[("XDG_SESSION_TYPE", "wayland")][..],
        &[("XDG_SESSION_TYPE", " Wayland ")],
        &[("WAYLAND_DISPLAY", "wayland-0")],
        &[("XDG_SESSION_TYPE", "wayland"), (DMABUF, "")],
        &[("XDG_SESSION_TYPE", "wayland"), (DMABUF, "   ")],
    ] {
        assert!(plan(true, env).contains(&(DMABUF, "1".into())));
    }
}

#[test]
fn wayland_guard_skips_override_x11_and_non_linux() {
    for (is_linux, env) in [
        (true, &[("XDG_SESSION_TYPE", "wayland"), (DMABUF, "0")][..]),
        (true, &[("XDG_SESSION_TYPE", "wayland"), (DMABUF, "1")]),
        (true, &[("XDG_SESSION_TYPE", "x11")]),
        (
            true,
            &[("XDG_SESSION_TYPE", "x11"), ("WAYLAND_DISPLAY", " ")],
        ),
        (
            false,
            &[
                ("XDG_SESSION_TYPE", "wayland"),
                ("WAYLAND_DISPLAY", "wayland-0"),
            ],
        ),
    ] {
        assert!(plan(is_linux, env).iter().all(|(key, _)| *key != DMABUF));
    }
}
