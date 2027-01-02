use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffLine {
    pub new_line: u32,
    pub added: bool,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hunk {
    pub new_start: u32,
    pub new_len: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileDiff {
    pub hunks: Vec<Hunk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathLookup<'a> {
    Lines(&'a FileDiff),
    Deleted,
    Binary,
    NoHunks,
    NotInDiff,
    UnsafePath,
}

#[derive(Debug, Default)]
pub(crate) struct DiffIndex {
    files: HashMap<String, FileEntry>,
}

#[derive(Debug)]
enum FileEntry {
    Lines(FileDiff),
    Deleted,
    Binary,
    NoHunks,
}

#[derive(Debug, Default)]
struct PendingFile {
    path: Option<String>,
    deleted: bool,
    binary: bool,
    hunks: Vec<Hunk>,
}

impl PendingFile {
    fn flush(self, files: &mut HashMap<String, FileEntry>) {
        let Some(path) = self.path else {
            return;
        };
        let entry = if self.deleted {
            FileEntry::Deleted
        } else if self.binary {
            FileEntry::Binary
        } else if self.hunks.is_empty() {
            FileEntry::NoHunks
        } else {
            FileEntry::Lines(FileDiff { hunks: self.hunks })
        };
        files.insert(path, entry);
    }
}

impl DiffIndex {
    pub(crate) fn parse(patch: &str) -> Self {
        let mut files = HashMap::new();
        let mut current: Option<PendingFile> = None;
        let mut in_binary_payload = false;

        let lines: Vec<&str> = patch
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if let Some(rest) = line.strip_prefix("diff --git ") {
                if let Some(prev) = current.take() {
                    prev.flush(&mut files);
                }
                in_binary_payload = false;
                let mut pending = PendingFile::default();
                if let Some((_, b_raw)) = parse_diff_git_pair(rest) {
                    let b_unquoted = unquote_git_path(&b_raw);
                    if let Some(norm) = normalize_path(strip_b_prefix(&b_unquoted)) {
                        pending.path = Some(norm);
                    }
                }
                current = Some(pending);
                i += 1;
                continue;
            }

            if in_binary_payload {
                i += 1;
                continue;
            }

            let Some(pending) = current.as_mut() else {
                i += 1;
                continue;
            };

            if line.starts_with("deleted file mode ") {
                pending.deleted = true;
            } else if let Some(rest) = line.strip_prefix("rename to ") {
                let unquoted = unquote_git_path(rest.trim());
                if let Some(norm) = normalize_path(&unquoted) {
                    pending.path = Some(norm);
                }
            } else if let Some(rest) = line.strip_prefix("+++ ") {
                let trimmed = rest.trim();
                if trimmed == "/dev/null" {
                    pending.deleted = true;
                } else {
                    let unquoted = unquote_git_path(trimmed);
                    if let Some(norm) = normalize_path(strip_b_prefix(&unquoted)) {
                        pending.path = Some(norm);
                    }
                }
            } else if (line.starts_with("Binary files ") && line.ends_with(" differ"))
                || line == "GIT binary patch"
            {
                pending.binary = true;
                in_binary_payload = true;
            } else if line.starts_with("@@ ")
                && let Some((rem_old, new_start, new_len)) = parse_hunk_header(line)
            {
                i += 1;
                pending
                    .hunks
                    .push(parse_hunk(&lines, &mut i, rem_old, new_start, new_len));
                continue;
            }
            i += 1;
        }

        if let Some(prev) = current.take() {
            prev.flush(&mut files);
        }

        Self { files }
    }

    pub(crate) fn lookup(&self, raw_path: &str) -> PathLookup<'_> {
        let Some(norm) = normalize_path(raw_path) else {
            return PathLookup::UnsafePath;
        };
        if let Some(entry) = self.files.get(&norm) {
            return entry_to_lookup(entry);
        }
        if let Some(stripped) = norm.strip_prefix("b/").or_else(|| norm.strip_prefix("a/"))
            && let Some(entry) = self.files.get(stripped)
        {
            return entry_to_lookup(entry);
        }
        PathLookup::NotInDiff
    }
}

fn entry_to_lookup(entry: &FileEntry) -> PathLookup<'_> {
    match entry {
        FileEntry::Lines(fd) => PathLookup::Lines(fd),
        FileEntry::Deleted => PathLookup::Deleted,
        FileEntry::Binary => PathLookup::Binary,
        FileEntry::NoHunks => PathLookup::NoHunks,
    }
}

fn strip_b_prefix(path: &str) -> &str {
    path.strip_prefix("b/").unwrap_or(path)
}

fn parse_hunk(
    lines: &[&str],
    idx: &mut usize,
    mut rem_old: u32,
    new_start: u32,
    new_len: u32,
) -> Hunk {
    let mut rem_new = new_len;
    let mut cur_new = new_start;
    let mut hunk_lines = Vec::new();
    while *idx < lines.len() && (rem_old > 0 || rem_new > 0) {
        let hline = lines[*idx];
        if let Some(text) = hline.strip_prefix(' ') {
            if rem_old == 0 || rem_new == 0 {
                break;
            }
            rem_old -= 1;
            rem_new -= 1;
            hunk_lines.push(DiffLine {
                new_line: cur_new,
                added: false,
                text: text.to_owned(),
            });
            cur_new = cur_new.saturating_add(1);
            *idx += 1;
        } else if let Some(text) = hline.strip_prefix('+') {
            if rem_new == 0 {
                break;
            }
            rem_new -= 1;
            hunk_lines.push(DiffLine {
                new_line: cur_new,
                added: true,
                text: text.to_owned(),
            });
            cur_new = cur_new.saturating_add(1);
            *idx += 1;
        } else if hline.starts_with('-') {
            if rem_old == 0 {
                break;
            }
            rem_old -= 1;
            *idx += 1;
        } else if hline.starts_with('\\') {
            *idx += 1;
        } else {
            break;
        }
    }
    Hunk {
        new_start,
        new_len,
        lines: hunk_lines,
    }
}

pub(crate) fn normalize_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let slash = trimmed.replace('\\', "/");
    if slash.starts_with('/') {
        return None;
    }
    let bytes = slash.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let mut parts = Vec::new();
    for seg in slash.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn parse_diff_git_pair(rest: &str) -> Option<(String, String)> {
    let (a, rem) = take_git_token(rest.trim_start())?;
    let (b, _) = take_git_token(rem.trim_start())?;
    Some((a, b))
}

fn take_git_token(s: &str) -> Option<(String, &str)> {
    if s.is_empty() {
        return None;
    }
    if let Some(after_quote) = s.strip_prefix('"') {
        let mut escaped = false;
        for (idx, ch) in after_quote.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                let end = 1 + idx + 1;
                return Some((s[..end].to_owned(), &s[end..]));
            }
        }
        None
    } else {
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        Some((s[..end].to_owned(), &s[end..]))
    }
}

fn unquote_git_path(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.to_owned();
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let raw_bytes = inner.as_bytes();
    let mut i = 0;
    while i < raw_bytes.len() {
        if raw_bytes[i] == b'\\' && i + 1 < raw_bytes.len() {
            let next = raw_bytes[i + 1];
            match next {
                b'\\' => {
                    bytes.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    bytes.push(b'"');
                    i += 2;
                }
                b't' => {
                    bytes.push(b'\t');
                    i += 2;
                }
                b'n' => {
                    bytes.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    bytes.push(b'\r');
                    i += 2;
                }
                b'0'..=b'3'
                    if i + 3 < raw_bytes.len()
                        && (b'0'..=b'7').contains(&raw_bytes[i + 2])
                        && (b'0'..=b'7').contains(&raw_bytes[i + 3]) =>
                {
                    let val = ((next - b'0') << 6)
                        | ((raw_bytes[i + 2] - b'0') << 3)
                        | (raw_bytes[i + 3] - b'0');
                    bytes.push(val);
                    i += 4;
                }
                other => {
                    bytes.push(other);
                    i += 2;
                }
            }
        } else {
            bytes.push(raw_bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let header = &rest[..end];
    let mut parts = header.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let (_, old_len) = parse_range(old_part)?;
    let (new_start, new_len) = parse_range(new_part)?;
    Some((old_len, new_start, new_len))
}

fn parse_range(part: &str) -> Option<(u32, u32)> {
    if let Some((start_s, len_s)) = part.split_once(',') {
        Some((start_s.parse().ok()?, len_s.parse().ok()?))
    } else {
        Some((part.parse().ok()?, 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tc_48_01_modified_file_two_hunks_mixed_lines() {
        let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,4 @@
 fn a() {
-    old_one();
+    new_one();
     keep();
 }
@@ -10,3 +10,4 @@
 fn b() {
+    added_in_hunk2();
     stay();
 }
";
        let idx = DiffIndex::parse(patch);
        let PathLookup::Lines(fd) = idx.lookup("src/lib.rs") else {
            panic!("expected Lines");
        };
        assert_eq!(fd.hunks.len(), 2);
        assert_eq!(fd.hunks[0].new_start, 1);
        assert_eq!(fd.hunks[0].new_len, 4);
        let lines0: Vec<(u32, bool, &str)> = fd.hunks[0]
            .lines
            .iter()
            .map(|l| (l.new_line, l.added, l.text.as_str()))
            .collect();
        assert_eq!(
            lines0,
            vec![
                (1, false, "fn a() {"),
                (2, true, "    new_one();"),
                (3, false, "    keep();"),
                (4, false, "}"),
            ]
        );
        assert_eq!(fd.hunks[1].new_start, 10);
        assert_eq!(fd.hunks[1].new_len, 4);
        assert_eq!(fd.hunks[1].lines[1].new_line, 11);
        assert!(fd.hunks[1].lines[1].added);
    }

    #[test]
    fn tc_48_02_single_line_hunks_without_counts() {
        let patch = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -3 +3 @@
-old
+new
@@ -0,0 +1 @@
+first
@@ -1,2 +1 @@
-gone
 keep
";
        let idx = DiffIndex::parse(patch);
        let PathLookup::Lines(fd) = idx.lookup("a.rs") else {
            panic!("expected Lines");
        };
        assert_eq!(fd.hunks.len(), 3);
        assert_eq!((fd.hunks[0].new_start, fd.hunks[0].new_len), (3, 1));
        assert_eq!((fd.hunks[1].new_start, fd.hunks[1].new_len), (1, 1));
        assert_eq!((fd.hunks[2].new_start, fd.hunks[2].new_len), (1, 1));
    }

    #[test]
    fn tc_48_03_new_file_added() {
        let patch = "\
diff --git a/feat.txt b/feat.txt
new file mode 100644
index 0000000..1234567
--- /dev/null
+++ b/feat.txt
@@ -0,0 +1,2 @@
+line1
+line2
";
        let idx = DiffIndex::parse(patch);
        let PathLookup::Lines(fd) = idx.lookup("feat.txt") else {
            panic!("expected Lines");
        };
        assert_eq!(fd.hunks.len(), 1);
        assert_eq!(fd.hunks[0].lines[0].new_line, 1);
        assert_eq!(fd.hunks[0].lines[1].new_line, 2);
    }

    #[test]
    fn tc_48_04_deleted_file_and_pure_deletion_hunk() {
        let patch = "\
diff --git a/gone.rs b/gone.rs
deleted file mode 100644
--- a/gone.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-a
-b
diff --git a/trimmed.rs b/trimmed.rs
--- a/trimmed.rs
+++ b/trimmed.rs
@@ -5,3 +4,0 @@
-x
-y
-z
";
        let idx = DiffIndex::parse(patch);
        assert_eq!(idx.lookup("gone.rs"), PathLookup::Deleted);
        let PathLookup::Lines(fd) = idx.lookup("trimmed.rs") else {
            panic!("expected Lines");
        };
        assert_eq!(fd.hunks.len(), 1);
        assert_eq!(fd.hunks[0].new_len, 0);
        assert!(fd.hunks[0].lines.is_empty());
    }

    #[test]
    fn tc_48_05_renamed_files_with_and_without_hunks() {
        let patch = "\
diff --git a/old_edit.rs b/new_edit.rs
similarity index 80%
rename from old_edit.rs
rename to new_edit.rs
--- a/old_edit.rs
+++ b/new_edit.rs
@@ -1,1 +1,1 @@
-a
+b
diff --git a/old_pure.rs b/new_pure.rs
similarity index 100%
rename from old_pure.rs
rename to new_pure.rs
";
        let idx = DiffIndex::parse(patch);
        assert!(matches!(idx.lookup("new_edit.rs"), PathLookup::Lines(_)));
        assert_eq!(idx.lookup("old_edit.rs"), PathLookup::NotInDiff);
        assert_eq!(idx.lookup("new_pure.rs"), PathLookup::NoHunks);
        assert_eq!(idx.lookup("old_pure.rs"), PathLookup::NotInDiff);
    }

    #[test]
    fn tc_48_06_binary_files_and_git_binary_patch_followed_by_text() {
        let patch = "\
diff --git a/img.png b/img.png
Binary files a/img.png and b/img.png differ
diff --git a/bin.dat b/bin.dat
GIT binary patch
literal 12
@@ -1,1 +1,1 @@ fake
+++ b/fake.rs

diff --git a/ok.rs b/ok.rs
--- a/ok.rs
+++ b/ok.rs
@@ -1,1 +1,1 @@
-old
+new
";
        let idx = DiffIndex::parse(patch);
        assert_eq!(idx.lookup("img.png"), PathLookup::Binary);
        assert_eq!(idx.lookup("bin.dat"), PathLookup::Binary);
        assert_eq!(idx.lookup("fake.rs"), PathLookup::NotInDiff);
        assert!(matches!(idx.lookup("ok.rs"), PathLookup::Lines(_)));
    }

    #[test]
    fn tc_48_07_no_newline_marker_and_crlf_equivalence() {
        let lf = "\
diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -1,2 +1,2 @@
-old
\\ No newline at end of file
+new
\\ No newline at end of file
 keep
";
        let crlf = lf.replace('\n', "\r\n");
        let idx_lf = DiffIndex::parse(lf);
        let idx_crlf = DiffIndex::parse(&crlf);
        assert_eq!(idx_lf.lookup("f.rs"), idx_crlf.lookup("f.rs"));
        let PathLookup::Lines(fd) = idx_crlf.lookup("f.rs") else {
            panic!("expected Lines");
        };
        assert_eq!(fd.hunks[0].lines.len(), 2);
        assert!(!fd.hunks[0].lines[0].text.contains('\r'));
    }

    #[test]
    fn tc_48_08_quoted_paths_and_normalization_and_unsafe_paths() {
        let patch = "\
diff --git \"a/dir/my file.rs\" \"b/dir/my file.rs\"
--- \"a/dir/my file.rs\"
+++ \"b/dir/my file.rs\"
@@ -1 +1 @@
-a
+b
diff --git \"a/caf\\303\\251.rs\" \"b/caf\\303\\251.rs\"
--- \"a/caf\\303\\251.rs\"
+++ \"b/caf\\303\\251.rs\"
@@ -1 +1 @@
-a
+b
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1 @@
-a
+b
diff --git a/b/c.rs b/b/c.rs
--- a/b/c.rs
+++ b/b/c.rs
@@ -1 +1 @@
-a
+b
";
        let idx = DiffIndex::parse(patch);
        assert!(matches!(idx.lookup("dir/my file.rs"), PathLookup::Lines(_)));
        assert!(matches!(idx.lookup("café.rs"), PathLookup::Lines(_)));
        assert!(matches!(idx.lookup("./src/a.rs"), PathLookup::Lines(_)));
        assert!(matches!(idx.lookup(".\\src\\a.rs"), PathLookup::Lines(_)));
        assert!(matches!(idx.lookup("src\\a.rs"), PathLookup::Lines(_)));
        assert!(matches!(idx.lookup("b/src/a.rs"), PathLookup::Lines(_)));
        assert!(matches!(idx.lookup("  src/a.rs "), PathLookup::Lines(_)));
        assert!(matches!(idx.lookup("b/c.rs"), PathLookup::Lines(_)));
        assert_eq!(idx.lookup("../etc/x"), PathLookup::UnsafePath);
        assert_eq!(idx.lookup("/abs/path.rs"), PathLookup::UnsafePath);
        assert_eq!(idx.lookup("C:\\win\\path.rs"), PathLookup::UnsafePath);
    }

    #[test]
    fn tc_48_09_malformed_truncated_lookalike_and_fuzz_never_panic() {
        assert_eq!(DiffIndex::parse("").lookup("a.rs"), PathLookup::NotInDiff);
        let _ = DiffIndex::parse("garbage\n@@ -x +y @@\n+line\n");
        let lookalike = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -1,1 +1,3 @@
+++ b/not_a_header
+diff --git a/fake b/fake
 keep
";
        let idx = DiffIndex::parse(lookalike);
        let PathLookup::Lines(fd) = idx.lookup("x.rs") else {
            panic!("expected Lines");
        };
        assert_eq!(fd.hunks[0].lines.len(), 3);
        assert_eq!(fd.hunks[0].lines[0].text, "++ b/not_a_header");
        assert_eq!(fd.hunks[0].lines[1].text, "diff --git a/fake b/fake");
        assert_eq!(idx.lookup("fake"), PathLookup::NotInDiff);

        // Truncated hunk
        let truncated = "\
diff --git a/t.rs b/t.rs
--- a/t.rs
+++ b/t.rs
@@ -1,5 +1,5 @@
+only_one
diff --git a/u.rs b/u.rs
--- a/u.rs
+++ b/u.rs
@@ -1 +1 @@
-a
+b
";
        let idx2 = DiffIndex::parse(truncated);
        assert!(matches!(idx2.lookup("t.rs"), PathLookup::Lines(_)));
        assert!(matches!(idx2.lookup("u.rs"), PathLookup::Lines(_)));

        // Fuzz-ish loop over random prefixes
        let prefixes = [
            "diff --git ",
            "+++ ",
            "--- ",
            "@@ ",
            "+",
            "-",
            " ",
            "\\",
            "GIT binary patch",
        ];
        let mut big = String::new();
        for i in 0..1000 {
            big.push_str(prefixes[i % prefixes.len()]);
            big.push_str("payload\n");
        }
        let _ = DiffIndex::parse(&big);
    }
}
