//! Terminal link discovery and validated dispatch to the default browser.

use std::{fmt, net::Ipv6Addr, ops::Range, rc::Rc, sync::Arc};

use core_protocol::{MAX_TERMINAL_URL_BYTES, StyledRun, Vt100Snapshot};
use dioxus::html::{Modifiers, input_data::MouseButton};

const SCHEMES: [&str; 2] = ["https://", "http://"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlOpenError {
    DisallowedScheme,
    InvalidUrl,
    Unavailable,
    LaunchFailed,
}

impl fmt::Display for UrlOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DisallowedScheme => "only HTTP and HTTPS links can be opened",
            Self::InvalidUrl => "invalid terminal URL",
            Self::Unavailable => "browser launching is unavailable",
            Self::LaunchFailed => "could not launch the default browser",
        })
    }
}

impl std::error::Error for UrlOpenError {}

pub fn validate_external_url(raw: &str) -> Result<String, UrlOpenError> {
    let scheme = scheme_at(raw.as_bytes()).ok_or(UrlOpenError::DisallowedScheme)?;
    let rest = &raw[scheme.len()..];
    if raw.len() > MAX_TERMINAL_URL_BYTES || !raw.chars().all(url_char) {
        return Err(UrlOpenError::InvalidUrl);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = match authority.rsplit_once('@') {
        Some((user_info, host_port))
            if !user_info.is_empty() && user_info.chars().all(user_info_char) =>
        {
            host_port
        }
        Some(_) => return Err(UrlOpenError::InvalidUrl),
        None => authority,
    };
    if !valid_host_port(host_port) {
        return Err(UrlOpenError::InvalidUrl);
    }
    Ok(format!("{scheme}{rest}"))
}

fn scheme_at(text: &[u8]) -> Option<&'static str> {
    SCHEMES.into_iter().find(|scheme| {
        text.get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme.as_bytes()))
    })
}

fn url_char(ch: char) -> bool {
    !ch.is_control()
        && !ch.is_whitespace()
        && !matches!(ch, '<' | '>' | '"' | '\\' | '^' | '`' | '{' | '}' | '|')
}

fn user_info_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || "-._~%!$&'()*+,;=:".contains(ch)
}

fn valid_host_port(authority: &str) -> bool {
    fn valid_port(port: &str) -> bool {
        port.bytes().all(|byte| byte.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|n| n > 0)
    }
    if let Some(ipv6) = authority.strip_prefix('[') {
        return ipv6.split_once(']').is_some_and(|(host, suffix)| {
            host.parse::<Ipv6Addr>().is_ok()
                && (suffix.is_empty() || suffix.strip_prefix(':').is_some_and(valid_port))
        });
    }
    let (host, port) = authority
        .split_once(':')
        .map_or((authority, None), |(host, port)| (host, Some(port)));
    !host.is_empty()
        && !host.starts_with('-')
        && host.chars().any(char::is_alphanumeric)
        && host
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '.' | '_'))
        && port.is_none_or(valid_port)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowLinkSegment {
    pub run: StyledRun,
    pub url: Option<Arc<str>>,
}

struct Link {
    bytes: Range<usize>,
    url: Arc<str>,
    explicit: bool,
}

#[derive(Default)]
struct LogicalLine {
    text: String,
    plain_start: usize,
    links: Vec<Link>,
    rejected: Vec<Range<usize>>,
}

impl LogicalLine {
    fn append(&mut self, row: &[StyledRun]) {
        for run in row {
            let start = self.text.len();
            if let Some(raw) = &run.hyperlink {
                self.finish_plain();
                self.plain_start = start + run.text.len();
                if run.text.is_empty() {
                    continue;
                }
                if let Ok(url) = validate_external_url(raw) {
                    self.links.push(Link {
                        bytes: start..self.plain_start,
                        url: Arc::from(url),
                        explicit: true,
                    });
                } else {
                    self.rejected.push(start..self.plain_start);
                }
            }
            self.text.push_str(&run.text);
        }
    }

    fn finish_plain(&mut self) {
        find_plain_urls(
            &self.text[self.plain_start..],
            self.plain_start,
            &mut self.links,
        );
    }

    fn finish(&mut self) {
        self.finish_plain();
        if self.rejected.is_empty() {
            return;
        }
        let mut blocked = rejected_tokens(&self.text, &self.rejected).peekable();
        self.links.retain(|link| {
            if link.explicit {
                return true;
            }
            while blocked
                .peek()
                .is_some_and(|token| token.end <= link.bytes.start)
            {
                blocked.next();
            }
            blocked
                .peek()
                .is_none_or(|token| token.start >= link.bytes.end)
        });
    }
}

fn rejected_tokens<'a>(
    text: &'a str,
    rejected: &'a [Range<usize>],
) -> impl Iterator<Item = Range<usize>> + 'a {
    let mut markers = rejected.iter().peekable();
    let mut start = 0;
    text.split_inclusive(char::is_whitespace)
        .filter_map(move |chunk| {
            let token = start..start + chunk.trim_end_matches(char::is_whitespace).len();
            start += chunk.len();
            while markers
                .peek()
                .is_some_and(|marker| marker.end <= token.start)
            {
                markers.next();
            }
            (!token.is_empty()
                && markers
                    .peek()
                    .is_some_and(|marker| marker.start < token.end))
            .then_some(token)
        })
}

/// Returns full, style-preserving segments for linked rows and empty vectors for other rows.
pub fn extract_snapshot_links(snapshot: &Vt100Snapshot) -> Vec<Vec<RowLinkSegment>> {
    let mut result = vec![Vec::new(); snapshot.rows.len()];
    let legacy = snapshot.wrapped_rows.is_none();
    let mut start = 0;
    while let Some(row) = snapshot.rows.get(start) {
        let try_legacy = legacy
            && snapshot
                .rows
                .get(start + 1)
                .is_some_and(|next| continuation_row(next));
        if !snapshot.is_row_wrapped(start) && !row_may_have_link(row, try_legacy) {
            start += 1;
            continue;
        }
        let mut end = start;
        let mut line = LogicalLine::default();
        loop {
            line.append(&snapshot.rows[end]);
            let Some(next) = snapshot.rows.get(end + 1) else {
                break;
            };
            if !(snapshot.is_row_wrapped(end)
                || legacy
                    && continuation_row(next)
                    && legacy_wrap(&line.text[line.plain_start..], next))
            {
                break;
            }
            end += 1;
        }
        line.finish();
        project_links(
            &snapshot.rows[start..=end],
            &line.links,
            &mut result[start..=end],
        );
        start = end + 1;
    }
    result
}

fn row_may_have_link(row: &[StyledRun], try_legacy: bool) -> bool {
    // Check across style boundaries without joining or allocating a string.
    let mut tail = [0, 0];
    for run in row {
        if run.hyperlink.is_some() || run.text.contains("://") {
            return true;
        }
        let bytes = run.text.as_bytes();
        if tail == *b":/" && bytes.starts_with(b"/") || tail[1] == b':' && bytes.starts_with(b"//")
        {
            return true;
        }
        match bytes {
            [] => {}
            [byte] => tail = [tail[1], *byte],
            [.., first, second] => tail = [*first, *second],
        }
    }
    try_legacy
        && matches!(
            tail[1].to_ascii_lowercase(),
            b'h' | b't' | b'p' | b's' | b':' | b'/'
        )
}

fn continuation_row(row: &[StyledRun]) -> bool {
    row.iter()
        .find(|run| !run.text.is_empty())
        .is_some_and(|run| run.hyperlink.is_none() && run.text.starts_with(url_char))
}

fn legacy_wrap(plain: &str, next: &[StyledRun]) -> bool {
    let tail = plain.rsplit(char::is_whitespace).next().unwrap_or_default();
    if tail.is_empty() {
        return false;
    }

    // A new URL at the start of a row is independent of the preceding URL.
    let mut prefix = [0; 8];
    for (slot, byte) in prefix
        .iter_mut()
        .zip(next.iter().flat_map(|run| run.text.bytes()))
    {
        *slot = byte;
    }
    if scheme_at(&prefix).is_some() {
        return false;
    }
    tail.char_indices().any(|(start, _)| {
        if !left_boundary(tail, start) {
            return false;
        }
        let suffix = &tail[start..];
        scheme_at(suffix.as_bytes()).is_some() && suffix.chars().all(url_char)
            || SCHEMES.into_iter().any(|scheme| {
                scheme
                    .get(..suffix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(suffix))
                    && prefix[..scheme.len() - suffix.len()]
                        .eq_ignore_ascii_case(&scheme.as_bytes()[suffix.len()..])
            })
    })
}

fn left_boundary(text: &str, start: usize) -> bool {
    !text[..start].ends_with(char::is_alphanumeric)
}

fn find_plain_urls(mut text: &str, mut offset: usize, links: &mut Vec<Link>) {
    while let Some(start) = text.char_indices().find_map(|(start, ch)| {
        (matches!(ch, 'h' | 'H')
            && left_boundary(text, start)
            && scheme_at(&text.as_bytes()[start..]).is_some())
        .then_some(start)
    }) {
        let token = &text[start..];
        let end = token.find(char::is_whitespace).unwrap_or(token.len());
        let candidate = trim_url(&token[..end]);
        if let Ok(url) = validate_external_url(candidate) {
            links.push(Link {
                bytes: offset + start..offset + start + candidate.len(),
                url: Arc::from(url),
                explicit: false,
            });
        }
        offset += start + end;
        text = &token[end..];
    }
}

fn trim_url(token: &str) -> &str {
    let mut parens = 0;
    let mut brackets = 0;
    for ch in token.bytes() {
        match ch {
            b'(' => parens += 1,
            b')' => parens -= 1,
            b'[' => brackets += 1,
            b']' => brackets -= 1,
            _ => {}
        }
    }
    token.trim_end_matches(|ch| match ch {
        '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' => true,
        ')' if parens < 0 => {
            parens += 1;
            true
        }
        ']' if brackets < 0 => {
            brackets += 1;
            true
        }
        _ => false,
    })
}

fn project_links(rows: &[Vec<StyledRun>], links: &[Link], result: &mut [Vec<RowLinkSegment>]) {
    let mut links = links.iter().peekable();
    let mut offset = 0;
    for (row, segments) in rows.iter().zip(result) {
        let row_end = offset + row.iter().map(|run| run.text.len()).sum::<usize>();
        if links.peek().is_none_or(|link| link.bytes.start >= row_end) {
            offset = row_end;
            continue;
        }
        for run in row {
            let end = offset + run.text.len();
            let mut start = offset;
            while let Some(link) = links.peek().filter(|link| link.bytes.start < end) {
                let link_start = start.max(link.bytes.start);
                let link_end = end.min(link.bytes.end);
                if start < link_start {
                    segments.push(segment(run, start - offset..link_start - offset, None));
                }
                if link_start < link_end {
                    segments.push(segment(
                        run,
                        link_start - offset..link_end - offset,
                        Some(&link.url),
                    ));
                }
                start = link_end;
                if link.bytes.end > end {
                    break;
                }
                links.next();
            }
            if start < end || run.text.is_empty() {
                segments.push(segment(run, start - offset..end - offset, None));
            }
            offset = end;
        }
    }
}

fn segment(run: &StyledRun, range: Range<usize>, url: Option<&Arc<str>>) -> RowLinkSegment {
    RowLinkSegment {
        run: StyledRun {
            foreground: run.foreground,
            background: run.background,
            bold: run.bold,
            italic: run.italic,
            underline: run.underline,
            text: run.text[range].to_owned(),
            hyperlink: run.hyperlink.clone(),
        },
        url: url.cloned(),
    }
}

pub fn is_link_open_click(modifiers: Modifiers, button: Option<MouseButton>) -> bool {
    button == Some(MouseButton::Primary)
        && modifiers.intersects(Modifiers::CONTROL | Modifiers::META | Modifiers::SUPER)
        && !modifiers.intersects(Modifiers::ALT | Modifiers::ALT_GRAPH | Modifiers::SHIFT)
}

type OpenUrl = dyn Fn(&str) -> Result<(), UrlOpenError>;

#[derive(Clone)]
pub struct LinkOpener(Rc<OpenUrl>);

impl LinkOpener {
    pub fn native() -> Self {
        Self::from_fn(launch_validated_url)
    }

    pub fn from_fn(open: impl Fn(&str) -> Result<(), UrlOpenError> + 'static) -> Self {
        Self(Rc::new(open))
    }

    pub fn open(&self, raw_url: &str) -> Result<(), UrlOpenError> {
        (self.0)(&validate_external_url(raw_url)?)
    }
}

pub fn open_external_url(raw_url: &str) -> Result<(), UrlOpenError> {
    LinkOpener::native().open(raw_url)
}

#[cfg(all(feature = "desktop", any(target_os = "linux", target_os = "macos")))]
fn launch_validated_url(url: &str) -> Result<(), UrlOpenError> {
    use std::process::{Command, Stdio};

    let program = if cfg!(target_os = "linux") {
        "xdg-open"
    } else {
        "open"
    };
    let mut child = Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| UrlOpenError::LaunchFailed)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(all(feature = "desktop", target_os = "windows"))]
fn launch_validated_url(url: &str) -> Result<(), UrlOpenError> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    let wide = |text: &str| {
        text.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>()
    };
    let verb = wide("open");
    let url = wide(url);
    // The strings stay NUL-terminated and live for the synchronous call.
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            url.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        Ok(())
    } else {
        Err(UrlOpenError::LaunchFailed)
    }
}

#[cfg(not(all(
    feature = "desktop",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
)))]
fn launch_validated_url(_: &str) -> Result<(), UrlOpenError> {
    Err(UrlOpenError::Unavailable)
}
