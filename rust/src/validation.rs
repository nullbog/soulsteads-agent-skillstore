//! Validation reports for portable Skillstore packages. Archive decoding and
//! tree integrity checks are separate from metadata and policy validation.

use crate::{
    frontmatter::parse_frontmatter,
    package::{path_check, unpack_ordered, File, PackageError, MAX_FILES, MAX_TOTAL_BYTES},
};
use regex::{bytes, Regex};
use serde::Serialize;
use std::{collections::HashSet, sync::LazyLock};

pub(crate) const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 1024;

static CREDENTIALS: LazyLock<[(&str, bytes::Regex); 2]> = LazyLock::new(|| {
    [
        (
            "private key block",
            bytes::Regex::new(r"(?-u)-----BEGIN [A-Z ]*PRIVATE KEY-----").unwrap(),
        ),
        (
            "AWS access key id",
            bytes::Regex::new(r"(?-u)\bAKIA[0-9A-Z]{16}\b").unwrap(),
        ),
    ]
});
static LINKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\]\(([^)#\s\x1c-\x1f]+)\)").unwrap());

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub ok: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
}

impl Report {
    fn finish(mut self) -> Self {
        self.ok = self.errors.is_empty();
        self
    }
}

fn whitespace(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

// Python prefers double quotes only when the input already contains a single
// quote, and escapes common control characters in path/name diagnostics.
pub(crate) fn repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() || (c != ' ' && whitespace(c)) => {
                let value = u32::from(c);
                if value <= 0xff {
                    out.push_str(&format!("\\x{value:02x}"));
                } else {
                    out.push_str(&format!("\\u{value:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn skill_name(name: &str) -> bool {
    // Python's anchored NAME_RE uses '$', which also matches before one
    // trailing newline. Preserve that report behavior in this internal slice.
    name.strip_suffix('\n')
        .unwrap_or(name)
        .split('-')
        .all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Validate one package archive without extracting it.
pub fn validate_archive(data: &[u8], expected_name: Option<&str>) -> Result<Report, PackageError> {
    let (tree, order) = unpack_ordered(data)?;
    Ok(validate(
        order.iter().map(|path| (path.as_str(), &tree[path])),
        expected_name,
    ))
}

/// Validate files in the source's iteration order so diagnostic order remains
/// observable. The crate's archive driver retains the original archive order.
pub fn validate<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a File)>,
    expected_name: Option<&str>,
) -> Report {
    let files: Vec<_> = files.into_iter().collect();
    let count = files.len();
    let bytes = files.iter().map(|(_, f)| f.content.len()).sum::<usize>();
    let mut report = Report {
        ok: false,
        errors: Vec::new(),
        warnings: Vec::new(),
        name: None,
        description: None,
        files: None,
        bytes: None,
    };
    if count > MAX_FILES {
        report
            .errors
            .push(format!("too many files ({count} > {MAX_FILES})"));
    }
    if bytes > MAX_TOTAL_BYTES {
        report.errors.push(format!(
            "package too large ({bytes} > {MAX_TOTAL_BYTES} bytes)"
        ));
    }
    let mut names = HashSet::new();
    let mut skill = None;
    for (path, file) in files {
        names.insert(path);
        if path == "SKILL.md" {
            skill = Some(&file.content);
        }
        if path_check(path).is_err() {
            report.errors.push(format!("unsafe path: {}", repr(path)));
            continue;
        }
        if matches!(
            path.split('/').next(),
            Some(".git" | ".hg" | ".svn" | ".skillstore")
        ) {
            report
                .errors
                .push(format!("reserved path not allowed in a package: {path}"));
        }
        for (label, pattern) in CREDENTIALS.iter() {
            if pattern.is_match(&file.content) {
                report
                    .errors
                    .push(format!("possible credential ({label}) in {path}"));
            }
        }
        if file.executable && !file.content.starts_with(b"#!") {
            report
                .warnings
                .push(format!("executable file without a shebang line: {path}"));
        }
    }

    let Some(skill) = skill else {
        report
            .errors
            .push("missing SKILL.md at the package root".into());
        return report.finish();
    };
    let (mapping, body) = match parse_frontmatter(skill) {
        Ok(result) => result,
        Err(message) => {
            report.errors.push(message);
            return report.finish();
        }
    };

    if let Some(name) = mapping
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        report.name = Some(name.into());
        if name.chars().count() > MAX_NAME {
            report.errors.push(format!(
                "frontmatter 'name' is longer than {MAX_NAME} characters"
            ));
        }
        if !skill_name(name) {
            report.errors.push("frontmatter 'name' must be lowercase letters, digits and single hyphens (e.g. 'my-skill')".into());
        }
        if let Some(expected) = expected_name
            .filter(|s| !s.is_empty())
            .filter(|s| *s != name)
        {
            report.errors.push(format!(
                "frontmatter 'name' is {} but the skill is {}",
                repr(name),
                repr(expected)
            ));
        }
    } else {
        report
            .errors
            .push("frontmatter 'name' is required and must be a string".into());
    }

    if let Some(description) = mapping
        .get("description")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim_matches(whitespace).is_empty())
    {
        report.description = Some(description.into());
        if description.chars().count() > MAX_DESCRIPTION {
            report.errors.push(format!(
                "frontmatter 'description' is longer than {MAX_DESCRIPTION} characters"
            ));
        }
    } else {
        report
            .errors
            .push("frontmatter 'description' is required and must be a non-empty string".into());
    }

    for key in ["license", "compatibility"] {
        if mapping.get(key).is_some_and(|v| v.as_str().is_none()) {
            report
                .errors
                .push(format!("frontmatter '{key}' must be a string"));
        }
    }
    if mapping.get("metadata").is_some_and(|v| !v.is_mapping()) {
        report
            .errors
            .push("frontmatter 'metadata' must be a mapping".into());
    }
    if mapping
        .get("allowed-tools")
        .is_some_and(|v| v.as_str().is_none() && !v.is_sequence())
    {
        report
            .errors
            .push("frontmatter 'allowed-tools' must be a string or list".into());
    }
    for key in mapping.keys() {
        if !matches!(
            key.as_str(),
            "name" | "description" | "license" | "compatibility" | "metadata" | "allowed-tools"
        ) {
            report
                .warnings
                .push(format!("non-standard frontmatter field: {key}"));
        }
    }
    if body.trim_matches(whitespace).is_empty() {
        report
            .warnings
            .push("SKILL.md has no instructions after the frontmatter".into());
    }
    if body.lines().count() > 500 {
        report.warnings.push(
            "SKILL.md body is longer than 500 lines; consider moving detail into reference files"
                .into(),
        );
    }
    for result in LINKS.captures_iter(&body) {
        let target = &result[1];
        if target.contains("://") || target.starts_with('/') || target.starts_with("mailto:") {
            continue;
        }
        let normalized = target
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect::<Vec<_>>()
            .join("/");
        if !names.contains(normalized.trim_start_matches(['.', '/'])) {
            report.warnings.push(format!(
                "SKILL.md links to a file that is not in the package: {target}"
            ));
        }
    }
    report.files = Some(count);
    report.bytes = Some(bytes);
    report.finish()
}
