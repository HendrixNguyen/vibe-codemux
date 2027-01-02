//! Shared terminal-noise stripping and UTF-8-safe truncation helpers.

/// Strips ANSI/VT escape sequences (CSI, C1 CSI, OSC/DCS/SOS/PM/APC, 2-byte ESC),
/// normalizes `\r\n` to `\n`, collapses `\r` line overwrites, and removes control
/// characters other than `\t` and `\n`.
pub(crate) fn strip_terminal_noise(raw: &str) -> String {
    let mut no_ansi = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') | Some('P') | Some('X') | Some('^') | Some('_') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\u{9b}' {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        no_ansi.push(ch);
    }

    let normalized = no_ansi.replace("\r\n", "\n");
    let mut out = String::with_capacity(normalized.len());
    for (idx, line) in normalized.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let visible = line.rsplit('\r').next().unwrap_or("");
        for ch in visible.chars() {
            if !ch.is_control() || ch == '\t' {
                out.push(ch);
            }
        }
    }
    out
}

/// Sanitizes untrusted text for bracketed-paste PTY delivery, ensuring no escape,
/// C1 CSI, NUL, or bracketed-paste boundary sequences can survive.
pub(crate) fn sanitize_paste_payload(raw: &str) -> String {
    let cleaned = strip_terminal_noise(raw);
    let mut out = String::with_capacity(cleaned.len());
    for ch in cleaned.chars() {
        if ch != '\x1b' && ch != '\u{9b}' && ch != '\0' {
            out.push(ch);
        }
    }
    out
}

/// Truncates `s` to at most `max_bytes` from the start on a valid UTF-8 char boundary.
pub(crate) fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Truncates `s` to at most `max_bytes` from the end on a valid UTF-8 char boundary.
pub(crate) fn truncate_utf8_suffix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}
