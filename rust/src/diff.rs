//! Python-compatible package diff rendering over in-memory trees.
//!
//! The matcher follows difflib SequenceMatcher's default (no explicit junk,
//! automatic suppression of popular items as match anchors). LF is the only
//! line delimiter, so CRLF bytes are retained within lines.

use crate::package::Tree;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffReport {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub modified: Vec<String>,
    pub changed: bool,
    pub diff: String,
}

#[derive(Clone, Copy, Debug)]
struct Span {
    equal: bool,
    a1: usize,
    a2: usize,
    b1: usize,
    b2: usize,
}

fn longest(
    a: &[&str],
    b: &[&str],
    b2j: &HashMap<&str, Vec<usize>>,
    (a1, a2, b1, b2): (usize, usize, usize, usize),
) -> (usize, usize, usize) {
    let (mut best_i, mut best_j, mut best_len) = (a1, b1, 0);
    let mut previous: HashMap<usize, usize> = HashMap::new();
    for (offset, line) in a[a1..a2].iter().enumerate() {
        let i = a1 + offset;
        let mut current = HashMap::new();
        if let Some(positions) = b2j.get(*line) {
            for &j in positions
                .iter()
                .skip(positions.partition_point(|&j| j < b1))
            {
                if j >= b2 {
                    break;
                }
                let length = 1 + j
                    .checked_sub(1)
                    .and_then(|prev| previous.get(&prev).copied())
                    .unwrap_or(0);
                current.insert(j, length);
                // Strict comparison retains the first equally long match.
                if length > best_len {
                    (best_i, best_j, best_len) = (i + 1 - length, j + 1 - length, length);
                }
            }
        }
        previous = current;
    }
    // Popular lines cannot anchor, but may extend a match.
    while best_i > a1 && best_j > b1 && a[best_i - 1] == b[best_j - 1] {
        best_i -= 1;
        best_j -= 1;
        best_len += 1;
    }
    while best_i + best_len < a2
        && best_j + best_len < b2
        && a[best_i + best_len] == b[best_j + best_len]
    {
        best_len += 1;
    }
    (best_i, best_j, best_len)
}

fn matching(a: &[&str], b: &[&str]) -> Vec<(usize, usize, usize)> {
    let mut b2j: HashMap<&str, Vec<usize>> = HashMap::new();
    for (j, line) in b.iter().enumerate() {
        b2j.entry(line).or_default().push(j);
    }
    if b.len() >= 200 {
        let threshold = b.len() / 100 + 1;
        b2j.retain(|_, indices| indices.len() <= threshold);
    }
    let mut stack = vec![(0, a.len(), 0, b.len())];
    let mut blocks = Vec::new();
    while let Some(bounds @ (a1, a2, b1, b2)) = stack.pop() {
        let (i, j, n) = longest(a, b, &b2j, bounds);
        if n == 0 {
            continue;
        }
        blocks.push((i, j, n));
        if a1 < i && b1 < j {
            stack.push((a1, i, b1, j));
        }
        if i + n < a2 && j + n < b2 {
            stack.push((i + n, a2, j + n, b2));
        }
    }
    blocks.sort_unstable();
    let mut joined: Vec<(usize, usize, usize)> = Vec::new();
    for (i, j, n) in blocks {
        if let Some((ai, bi, len)) = joined.last_mut() {
            if *ai + *len == i && *bi + *len == j {
                *len += n;
                continue;
            }
        }
        joined.push((i, j, n));
    }
    joined.push((a.len(), b.len(), 0));
    joined
}

fn grouped(a: &[&str], b: &[&str]) -> Vec<Vec<Span>> {
    let (mut i, mut j) = (0, 0);
    let mut opcodes = Vec::new();
    for (m, n, size) in matching(a, b) {
        if i != m || j != n {
            opcodes.push(Span {
                equal: false,
                a1: i,
                a2: m,
                b1: j,
                b2: n,
            });
        }
        (i, j) = (m + size, n + size);
        if size != 0 {
            opcodes.push(Span {
                equal: true,
                a1: m,
                a2: i,
                b1: n,
                b2: j,
            });
        }
    }
    let context = 3;
    if let Some(first) = opcodes.first_mut().filter(|s| s.equal) {
        first.a1 = first.a1.max(first.a2.saturating_sub(context));
        first.b1 = first.b1.max(first.b2.saturating_sub(context));
    }
    if let Some(last) = opcodes.last_mut().filter(|s| s.equal) {
        last.a2 = last.a2.min(last.a1 + context);
        last.b2 = last.b2.min(last.b1 + context);
    }
    let mut groups = Vec::new();
    let mut group = Vec::new();
    for mut span in opcodes {
        if span.equal && span.a2 - span.a1 > 2 * context {
            group.push(Span {
                a2: span.a1 + context,
                b2: span.b1 + context,
                ..span
            });
            groups.push(std::mem::take(&mut group));
            span.a1 = span.a2 - context;
            span.b1 = span.b2 - context;
        }
        group.push(span);
    }
    if group.iter().any(|s| !s.equal) {
        groups.push(group);
    }
    groups
}

fn range(start: usize, end: usize) -> String {
    match end - start {
        0 => format!("{start},0"),
        1 => (start + 1).to_string(),
        len => format!("{},{len}", start + 1),
    }
}

fn line(out: &mut String, prefix: char, value: &str) {
    out.push(prefix);
    out.push_str(value);
    if !value.ends_with('\n') {
        out.push_str("\n\\ No newline at end of file\n");
    }
}

fn text(data: &[u8]) -> Option<&str> {
    if data.contains(&0) {
        None
    } else {
        std::str::from_utf8(data).ok()
    }
}

fn append_unified(out: &mut String, old: &str, new: &str, from: &str, to: &str) {
    let a: Vec<_> = old.split_inclusive('\n').collect();
    let b: Vec<_> = new.split_inclusive('\n').collect();
    let groups = grouped(&a, &b);
    if !groups.is_empty() {
        out.push_str(&format!("--- {from}\n+++ {to}\n"));
    }
    for group in groups {
        let first = group[0];
        let last = group[group.len() - 1];
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            range(first.a1, last.a2),
            range(first.b1, last.b2)
        ));
        for span in group {
            if span.equal {
                for value in &a[span.a1..span.a2] {
                    line(out, ' ', value);
                }
            } else {
                for value in &a[span.a1..span.a2] {
                    line(out, '-', value);
                }
                for value in &b[span.b1..span.b2] {
                    line(out, '+', value);
                }
            }
        }
    }
}

pub fn diff_trees(old: &Tree, new: &Tree, old_label: &str, new_label: &str) -> DiffReport {
    let mut report = DiffReport {
        added: vec![],
        removed: vec![],
        modified: vec![],
        changed: false,
        diff: String::new(),
    };
    let paths: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    for path in paths {
        let before = old.get(path);
        let after = new.get(path);
        match (before, after) {
            (None, Some(file)) => {
                report.added.push(path.clone());
                if file.content.is_empty() {
                    report.diff.push_str(&format!("Added empty file: {path}\n"));
                }
            }
            (Some(file), None) => {
                report.removed.push(path.clone());
                if file.content.is_empty() {
                    report
                        .diff
                        .push_str(&format!("Removed empty file: {path}\n"));
                }
            }
            (Some(a), Some(b)) if a != b => {
                report.modified.push(path.clone());
                if a.executable != b.executable {
                    let mode = |flag| if flag { "755" } else { "644" };
                    report.diff.push_str(&format!(
                        "Mode change {path}: {} -> {}\n",
                        mode(a.executable),
                        mode(b.executable)
                    ));
                }
            }
            _ => continue,
        }
        let a = before.map_or(&[][..], |f| f.content.as_slice());
        let b = after.map_or(&[][..], |f| f.content.as_slice());
        if a != b {
            if let (Some(a), Some(b)) = (text(a), text(b)) {
                let from = if before.is_some() {
                    format!("{old_label}/{path}")
                } else {
                    "/dev/null".into()
                };
                let to = if after.is_some() {
                    format!("{new_label}/{path}")
                } else {
                    "/dev/null".into()
                };
                append_unified(&mut report.diff, a, b, &from, &to);
            } else {
                report
                    .diff
                    .push_str(&format!("Binary file {path} differs\n"));
            }
        }
    }
    report.changed =
        !(report.added.is_empty() && report.removed.is_empty() && report.modified.is_empty());
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::File;

    fn file(content: &[u8], executable: bool) -> File {
        File {
            content: content.to_vec(),
            executable,
        }
    }

    #[test]
    fn python_oracle_mixed_content() {
        let old = Tree::from([
            ("SKILL.md".into(), file(b"a\r\nunchanged\nold", false)),
            ("empty-gone".into(), file(b"", false)),
            ("bin".into(), file(b"\0old", false)),
        ]);
        let new = Tree::from([
            ("SKILL.md".into(), file(b"b\r\nunchanged\nnew", true)),
            ("empty-added".into(), file(b"", false)),
            ("bin".into(), file(b"\xffnew", false)),
        ]);
        let diff = diff_trees(&old, &new, "v1", "v2");
        assert_eq!(diff.added, ["empty-added"]);
        assert_eq!(diff.removed, ["empty-gone"]);
        assert_eq!(diff.modified, ["SKILL.md", "bin"]);
        assert!(diff.changed);
        assert_eq!(
            diff.diff,
            "Mode change SKILL.md: 644 -> 755\n--- v1/SKILL.md\n+++ v2/SKILL.md\n@@ -1,3 +1,3 @@\n-a\r\n+b\r\n unchanged\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\nBinary file bin differs\nAdded empty file: empty-added\nRemoved empty file: empty-gone\n"
        );
    }

    #[test]
    fn python_oracle_popular_line_tie_break() {
        let old = "common\n".repeat(200) + "user-old\n" + &"common\n".repeat(5) + "end\n";
        let new = "common\n".repeat(199) + "user-new\n" + &"common\n".repeat(6) + "end\n";
        let old = Tree::from([("large".into(), file(old.as_bytes(), false))]);
        let new = Tree::from([("large".into(), file(new.as_bytes(), false))]);
        assert_eq!(
            diff_trees(&old, &new, "x", "y").diff,
            "--- x/large\n+++ y/large\n@@ -197,8 +197,8 @@\n common\n common\n common\n-common\n-user-old\n+user-new\n+common\n common\n common\n common\n"
        );
    }

    #[test]
    fn insertion_range_and_absent_paths() {
        let old = Tree::new();
        let new = Tree::from([("name".into(), file(b"insert\n", false))]);
        assert_eq!(
            diff_trees(&old, &new, "old", "new").diff,
            "--- /dev/null\n+++ new/name\n@@ -0,0 +1 @@\n+insert\n"
        );
        assert!(!diff_trees(&new, &new, "old", "new").changed);
    }
}
