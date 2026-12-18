//! Environment updates to apply before starting the desktop runtime.

pub fn merge_no_proxy(existing: Option<&str>) -> String {
    let mut entries: Vec<&str> = Vec::new();
    for entry in existing
        .unwrap_or_default()
        .split(',')
        .map(str::trim_ascii)
        .filter(|entry| !entry.is_empty())
        .chain(["127.0.0.1", "localhost"])
    {
        if !entries
            .iter()
            .any(|known| known.eq_ignore_ascii_case(entry))
        {
            entries.push(entry);
        }
    }
    entries.join(",")
}

pub fn is_wayland_session(get_env: impl Fn(&str) -> Option<String>) -> bool {
    get_env("XDG_SESSION_TYPE").is_some_and(|value| value.trim().eq_ignore_ascii_case("wayland"))
        || get_env("WAYLAND_DISPLAY").is_some_and(|value| !value.trim().is_empty())
}

pub fn plan_launch_env(
    is_linux: bool,
    get_env: impl Fn(&str) -> Option<String>,
) -> Vec<(&'static str, String)> {
    let upper = get_env("NO_PROXY");
    let lower = get_env("no_proxy");
    let mut updates = Vec::new();
    for (key, own, sibling) in [("NO_PROXY", &upper, &lower), ("no_proxy", &lower, &upper)] {
        let seed = [own, sibling]
            .into_iter()
            .filter_map(Option::as_deref)
            .find(|value| !value.trim_ascii().is_empty());
        let merged = merge_no_proxy(seed);
        if own.as_deref() != Some(merged.as_str()) {
            updates.push((key, merged));
        }
    }
    if is_linux
        && is_wayland_session(&get_env)
        && get_env("WEBKIT_DISABLE_DMABUF_RENDERER").is_none_or(|value| value.trim().is_empty())
    {
        updates.push(("WEBKIT_DISABLE_DMABUF_RENDERER", "1".into()));
    }
    updates
}
