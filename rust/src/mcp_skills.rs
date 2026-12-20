//! Read-only Skills-over-MCP projection of immutable reviewed registry releases.

use crate::{
    mcp_http_rpc::CallError,
    package::{self, Tree},
    recorded_version::RecordedVersion,
    registry::{Registry, RegistryError},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use num_bigint::BigUint;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::LazyLock,
};
use yaml_rust2::{
    parser::{Event, Parser, Tag},
    scanner::TScalarStyle,
};

const PREFIX: &str = "skill://versions/";
const PAGE_SIZE: usize = 8;
const RESOURCE_PAGE: usize = 4;
const MAX_ENTRY: usize = 256 * 1024;
const MAX_SKILL: usize = 16 * 1024 * 1024;
const YAML_TAG: &str = "tag:yaml.org,2002:";

fn usage(message: &str) -> CallError {
    CallError::Usage(json!({"ok":false,"error":"usage_error","message":message}))
}

fn normalize_error(error: RegistryError) -> CallError {
    match error {
        RegistryError::NotFound(_)
        | RegistryError::LookupNotFound(_)
        | RegistryError::NoReviewedRelease => CallError::NotFound,
        _ => CallError::Unavailable,
    }
}

trait Source {
    fn release(&self, name: &str, version: &str) -> Result<Value, CallError>;
    fn package(&self, name: &str, version: &str) -> Result<Vec<u8>, CallError>;
    fn list(&self) -> Result<Vec<Value>, CallError>;
}

impl Source for Registry {
    fn release(&self, name: &str, version: &str) -> Result<Value, CallError> {
        Registry::release(self, name, version).map_err(normalize_error)
    }
    fn package(&self, name: &str, version: &str) -> Result<Vec<u8>, CallError> {
        Registry::package(self, name, version).map_err(normalize_error)
    }
    fn list(&self) -> Result<Vec<Value>, CallError> {
        self.list_skills(None, false).map_err(normalize_error)
    }
}

fn valid_name(name: &str) -> bool {
    name.len() <= crate::validation::MAX_NAME
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn valid_version(version: &str) -> bool {
    RecordedVersion::parse(version).is_ok()
}

fn uri_parts(uri: &str) -> Option<(&str, &str)> {
    let mut fields = uri.strip_prefix(PREFIX)?.splitn(3, '/');
    let version = fields.next()?;
    let name = fields.next()?;
    let _suffix = fields.next()?;
    (valid_name(name) && valid_version(version)).then_some((version, name))
}

fn uri_path(path: &str) -> String {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut encoded = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[(byte >> 4) as usize]));
            encoded.push(char::from(HEX[(byte & 15) as usize]));
        }
    }
    encoded
}

fn mime(path: &str) -> &'static str {
    // Python's Skillstore checks the entire Markdown suffix before mimetypes,
    // including a basename of ".md". Other leading dots are not extensions.
    let file = path.rsplit('/').next().unwrap_or(path);
    if file
        .get(file.len().saturating_sub(3)..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".md"))
    {
        return "text/markdown";
    }
    fn split_ext(file: &str) -> Option<(&str, &str)> {
        file.rsplit_once('.')
            .filter(|(base, _)| base.bytes().any(|byte| byte != b'.'))
    }

    // A recognized compression suffix does not replace the underlying type.
    // The resource bytes themselves are never decompressed.
    let mut extension = split_ext(file).map(|(_, ext)| ext).unwrap_or("");
    if matches!(extension, "gz" | "bz2" | "xz" | "br" | "Z") {
        extension = split_ext(file)
            .and_then(|(base, _)| split_ext(base))
            .map(|(_, ext)| ext)
            .unwrap_or("");
    }
    let extension = extension.to_ascii_lowercase();
    match extension.as_str() {
        "md" | "markdown" => "text/markdown",
        "txt" | "srt" => "text/plain",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "vtt" => "text/vtt",
        "rst" => "text/prs.fallenstein.rst",
        "diff" | "patch" => "text/x-diff",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "py" => "text/x-python",
        "sh" => "text/x-sh",
        "c" => "text/x-csrc",
        "cpp" => "text/x-c++src",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "xml" => "application/xml",
        "svg" | "svgz" => "image/svg+xml",
        "ico" => "image/vnd.microsoft.icon",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "tif" | "tiff" => "image/tiff",
        "wasm" => "application/wasm",
        "sql" => "application/sql",
        "tex" => "text/x-tex",
        "rtf" => "application/rtf",
        "tar" | "tgz" | "tbz2" | "txz" | "taz" | "tz" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "apk" => "application/vnd.android.package-archive",
        "gz" => "application/gzip",
        "zst" => "application/zstd",
        "mp3" => "audio/mpeg",
        "aac" => "audio/aac",
        "wav" => "audio/x-wav",
        "ogg" | "oga" => "audio/ogg",
        "ogv" => "video/ogg",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "epub" => "application/epub+zip",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eml" => "message/rfc822",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

fn ascii_string_size(value: &str) -> usize {
    2 + value
        .chars()
        .map(|c| match c {
            '\\' | '"' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            ' '..='~' => 1,
            other => other.len_utf16() * 6,
        })
        .sum::<usize>()
}

fn ascii_json_size(value: &Value) -> usize {
    match value {
        Value::String(value) => ascii_string_size(value),
        Value::Object(map) => {
            2 + 2 * map.len().saturating_sub(1)
                + map
                    .iter()
                    .map(|(key, val)| ascii_string_size(key) + 2 + ascii_json_size(val))
                    .sum::<usize>()
        }
        Value::Array(items) => {
            2 + 2 * items.len().saturating_sub(1) + items.iter().map(ascii_json_size).sum::<usize>()
        }
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(number) => number.to_string().len(),
    }
}

#[derive(Clone, Copy)]
enum Projection {
    Skills,
    Resources,
}

#[derive(Clone)]
enum CoreValue {
    Scalar(Value),
    Array(Vec<CoreValue>),
    Object(BTreeMap<String, CoreValue>),
    // Resource methods validate the JSON size without serializing frontmatter.
    LargeInteger { json_size: usize },
}

impl CoreValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Scalar(value) => value.as_str(),
            _ => None,
        }
    }

    fn json_size(&self) -> usize {
        match self {
            Self::Scalar(value) => ascii_json_size(value),
            Self::Array(items) => {
                2 + 2 * items.len().saturating_sub(1)
                    + items.iter().map(Self::json_size).sum::<usize>()
            }
            Self::Object(map) => {
                2 + 2 * map.len().saturating_sub(1)
                    + map
                        .iter()
                        .map(|(key, val)| ascii_string_size(key) + 2 + val.json_size())
                        .sum::<usize>()
            }
            Self::LargeInteger { json_size } => *json_size,
        }
    }

    fn into_json(self) -> Result<Value, ()> {
        match self {
            Self::Scalar(value) => Ok(value),
            Self::Array(items) => items.into_iter().map(Self::into_json).collect(),
            Self::Object(map) => map
                .into_iter()
                .map(|(key, val)| Ok((key, val.into_json()?)))
                .collect::<Result<Map<_, _>, _>>()
                .map(Value::Object),
            Self::LargeInteger { .. } => Err(()),
        }
    }
}

static INT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[-+]?[0-9]+|0o[0-7]+|0x[0-9a-fA-F]+)$").unwrap());
static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"^(?:[-+]?(?:\.[0-9]+|[0-9]+(?:\.[0-9]*)?)(?:[eE][-+]?[0-9]+)?|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$"
).unwrap()
});

fn tag_name(tag: Option<&Tag>) -> Result<Option<&str>, ()> {
    let Some(tag) = tag else {
        return Ok(None);
    };
    if tag.handle.is_empty() && tag.suffix == "!" {
        return Ok(None);
    }
    if tag.handle == YAML_TAG {
        return Ok(Some(tag.suffix.as_str()));
    }
    if tag.handle.is_empty() {
        return tag.suffix.strip_prefix(YAML_TAG).map(Some).ok_or(());
    }
    Err(())
}

// Core implicit inference happens before this call. Explicit !!int also uses
// Python's integer constructor, where underscores between digits are accepted
// (and one underscore immediately after a radix prefix is permitted).
fn integer(text: &str, projection: Projection) -> Result<CoreValue, ()> {
    fn digits(raw: &str, radix: u32) -> Result<String, ()> {
        let mut normalized = String::with_capacity(raw.len());
        for part in raw.split('_') {
            if part.is_empty() {
                return Err(());
            }
            for ch in part.chars() {
                let ch = crate::recorded_version::decimal(ch).unwrap_or(ch);
                if !ch.is_ascii() || !ch.is_digit(radix) {
                    return Err(());
                }
                normalized.push(ch);
            }
        }
        Ok(normalized)
    }

    let prefixed = text
        .strip_prefix("0o")
        .map(|d| (d, 8))
        .or_else(|| text.strip_prefix("0x").map(|d| (d, 16)));
    let (value, radix, negative) = if let Some((raw, radix)) = prefixed {
        let raw = raw.trim_end();
        (
            digits(raw.strip_prefix('_').unwrap_or(raw), radix)?,
            radix,
            false,
        )
    } else {
        let text = text.trim();
        let (sign, raw) = text
            .strip_prefix('-')
            .map_or((false, text.strip_prefix('+').unwrap_or(text)), |raw| {
                (true, raw)
            });
        (digits(raw, 10)?, 10, sign)
    };
    let bounded = if negative {
        format!("-{value}").parse::<i64>().map(Value::from)
    } else {
        u64::from_str_radix(&value, radix).map(Value::from)
    };
    match bounded {
        Ok(value) => return Ok(CoreValue::Scalar(value)),
        Err(_) if matches!(projection, Projection::Skills) => return Err(()),
        Err(_) => {}
    }

    // The portable default JSON encoder limits integers to 4300 decimal
    // digits. Bound the radix conversion before allocating the decimal form.
    const MAX_DECIMAL_DIGITS: usize = 4300;
    const MAX_RADIX_DIGITS: usize = 5000;
    let len = if radix == 10 {
        if value.len() > MAX_DECIMAL_DIGITS {
            return Err(());
        }
        value.trim_start_matches('0').len()
    } else {
        let digits = value.trim_start_matches('0');
        if digits.len() > MAX_RADIX_DIGITS {
            return Err(());
        }
        BigUint::parse_bytes(digits.as_bytes(), radix)
            .ok_or(())?
            .to_str_radix(10)
            .len()
    };
    if len > MAX_DECIMAL_DIGITS {
        return Err(());
    }
    Ok(CoreValue::LargeInteger {
        json_size: len + usize::from(negative),
    })
}

fn scalar(
    text: String,
    style: TScalarStyle,
    tag: Option<&Tag>,
    projection: Projection,
) -> Result<CoreValue, ()> {
    let explicit = tag_name(tag)?;
    let infer = matches!(style, TScalarStyle::Plain)
        || tag.is_some_and(|t| t.handle.is_empty() && t.suffix == "!");
    let kind = explicit.unwrap_or_else(|| {
        if !infer {
            "str"
        } else if matches!(text.as_str(), "" | "~" | "null" | "Null" | "NULL") {
            "null"
        } else if matches!(
            text.as_str(),
            "true" | "True" | "TRUE" | "false" | "False" | "FALSE"
        ) {
            "bool"
        } else if INT.is_match(&text) {
            "int"
        } else if FLOAT.is_match(&text) {
            "float"
        } else {
            "str"
        }
    });
    match kind {
        "str" => Ok(text.into()),
        "null" => Ok(Value::Null),
        "bool" => match text.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" => Ok(true.into()),
            "false" | "no" | "off" => Ok(false.into()),
            _ => Err(()),
        },
        "int" => return integer(&text, projection),
        "float" => {
            // Python's allow_nan=False rejects all non-finite Core spellings.
            let parsed = crate::frontmatter::parse_float(&text).ok_or(())?;
            serde_json::Number::from_f64(parsed)
                .map(Value::Number)
                .ok_or(())
        }
        _ => Err(()),
    }
    .map(CoreValue::Scalar)
}

struct Core<'a> {
    parser: Parser<std::str::Chars<'a>>,
    anchors: HashMap<usize, CoreValue>,
    budget: usize,
    projection: Projection,
}

impl Core<'_> {
    fn next(&mut self) -> Result<Event, ()> {
        self.parser
            .next_token()
            .map(|(event, _)| event)
            .map_err(|_| ())
    }
    fn spend(&mut self, amount: usize) -> Result<(), ()> {
        self.budget = self.budget.checked_sub(amount).ok_or(())?;
        Ok(())
    }
    fn pairs(&mut self, depth: usize) -> Result<CoreValue, ()> {
        let mut pairs = Vec::new();
        loop {
            match self.next()? {
                Event::SequenceEnd => return Ok(CoreValue::Array(pairs)),
                Event::MappingStart(0, tag)
                    if matches!(tag_name(tag.as_ref())?, None | Some("map")) => {}
                _ => return Err(()),
            }
            self.spend(1)?;
            let key = self.next()?;
            let key = self.value(key, depth + 2)?;
            let value = self.next()?;
            let value = self.value(value, depth + 2)?;
            if !matches!(self.next()?, Event::MappingEnd) {
                return Err(());
            }
            // PyYAML's safe constructors preserve order and duplicates as
            // pairs, which become arrays on the wire, not JSON objects.
            pairs.push(CoreValue::Array(vec![key, value]));
        }
    }

    fn value(&mut self, event: Event, depth: usize) -> Result<CoreValue, ()> {
        if depth > 64 {
            return Err(());
        }
        self.spend(1)?;
        let (value, anchor) = match event {
            Event::Alias(id) => {
                let value = self.anchors.get(&id).ok_or(())?;
                let cost = value.json_size();
                self.spend(cost)?;
                return self.anchors.get(&id).cloned().ok_or(());
            }
            Event::Scalar(value, style, anchor, tag) => {
                (scalar(value, style, tag.as_ref(), self.projection)?, anchor)
            }
            Event::SequenceStart(anchor, tag)
                if matches!(tag_name(tag.as_ref())?, Some("omap" | "pairs")) =>
            {
                (self.pairs(depth)?, anchor)
            }
            Event::SequenceStart(anchor, tag)
                if matches!(tag_name(tag.as_ref())?, None | Some("seq")) =>
            {
                let mut seq = Vec::new();
                loop {
                    let next = self.next()?;
                    if matches!(next, Event::SequenceEnd) {
                        break;
                    }
                    seq.push(self.value(next, depth + 1)?);
                }
                (CoreValue::Array(seq), anchor)
            }
            Event::MappingStart(anchor, tag)
                if matches!(tag_name(tag.as_ref())?, None | Some("map")) =>
            {
                let mut map = BTreeMap::new();
                loop {
                    let next = self.next()?;
                    if matches!(next, Event::MappingEnd) {
                        break;
                    }
                    let CoreValue::Scalar(Value::String(key)) = self.value(next, depth + 1)? else {
                        return Err(());
                    };
                    let next = self.next()?;
                    let value = self.value(next, depth + 1)?;
                    map.insert(key, value);
                }
                (CoreValue::Object(map), anchor)
            }
            _ => return Err(()),
        };
        if anchor != 0 {
            self.spend(value.json_size())?;
            if self.anchors.insert(anchor, value.clone()).is_some() {
                return Err(());
            }
        }
        Ok(value)
    }
}

fn core_frontmatter(data: &[u8], projection: Projection) -> Result<CoreValue, ()> {
    let text = std::str::from_utf8(data)
        .map_err(|_| ())?
        .trim_start_matches('\u{feff}');
    let normalized = text.replace("\r\n", "\n");
    let parts = normalized.split(|c| {
        matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    });
    let mut parts = parts.peekable();
    if parts.next().map(str::trim) != Some("---") {
        return Err(());
    }
    let mut yaml = String::new();
    loop {
        let line = parts.next().ok_or(())?;
        if line.trim() == "---" {
            break;
        }
        if yaml.len() + line.len() + 1 > MAX_ENTRY {
            return Err(());
        }
        if !yaml.is_empty() {
            yaml.push('\n');
        }
        yaml.push_str(line);
    }
    let mut core = Core {
        parser: Parser::new_from_str(&yaml),
        anchors: HashMap::new(),
        budget: 2 * MAX_ENTRY,
        projection,
    };
    if !matches!(core.next()?, Event::StreamStart) || !matches!(core.next()?, Event::DocumentStart)
    {
        return Err(());
    }
    let event = core.next()?;
    let root = core.value(event, 0)?;
    if !matches!(root, CoreValue::Object(_))
        || !matches!(core.next()?, Event::DocumentEnd)
        || !matches!(core.next()?, Event::StreamEnd)
    {
        return Err(());
    }
    Ok(root)
}

struct Loaded {
    entry: Value,
    description: String,
    files: Tree,
    paths: BTreeMap<String, String>,
}

fn load(
    source: &impl Source,
    name: &str,
    version: &str,
    projection: Projection,
) -> Result<Loaded, CallError> {
    let release = source.release(name, version)?;
    if release["status"] != "reviewed" {
        return Err(CallError::NotFound);
    }
    let digest = release["digest"].as_str().ok_or(CallError::Unavailable)?;
    let packed = source.package(name, version)?;
    let files = package::unpack(&packed).map_err(|_| CallError::Unavailable)?;
    package::verify_digest(&files, digest, "reviewed MCP skill")
        .map_err(|_| CallError::Unavailable)?;
    let current = source.release(name, version)?;
    if current["status"] != "reviewed" || current["digest"] != digest {
        return Err(CallError::NotFound);
    }
    let index = package::manifest(&files);
    if index.values().map(|entry| entry.size).sum::<usize>() > MAX_SKILL {
        return Err(CallError::NotFound);
    }
    let file = files.get("SKILL.md").ok_or(CallError::Unavailable)?;
    let frontmatter =
        core_frontmatter(&file.content, projection).map_err(|_| CallError::NotFound)?;
    let CoreValue::Object(fields) = &frontmatter else {
        return Err(CallError::NotFound);
    };
    if fields.get("name").and_then(CoreValue::as_str) != Some(name) {
        return Err(CallError::NotFound);
    }
    let description = fields
        .get("description")
        .and_then(CoreValue::as_str)
        .ok_or(CallError::NotFound)?
        .to_owned();
    let root = format!("{PREFIX}{version}/{name}/");
    let mut paths = BTreeMap::new();
    let mut resources = Vec::new();
    for (path, metadata) in index {
        let uri = format!("{root}{}", uri_path(&path));
        resources.push(
            json!({"uri":uri,"digest":format!("sha256:{}", metadata.sha256),"size":metadata.size}),
        );
        paths.insert(uri, path);
    }
    let mut entry =
        json!({"uri":format!("{root}SKILL.md"),"frontmatter":null,"resources":resources});
    // Account for the full entry, including frontmatter, for both projections.
    if ascii_json_size(&entry) - ascii_json_size(&Value::Null) + frontmatter.json_size() > MAX_ENTRY
    {
        return Err(CallError::NotFound);
    }
    if matches!(projection, Projection::Skills) {
        entry["frontmatter"] = frontmatter.into_json().map_err(|_| CallError::NotFound)?;
    }
    Ok(Loaded {
        entry,
        description,
        files,
        paths,
    })
}

fn optional_cursor<'a>(
    params: &'a Map<String, Value>,
    message: &str,
) -> Result<Option<&'a str>, CallError> {
    match params.get("cursor") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(cursor)) => Ok(Some(cursor)),
        _ => Err(usage(message)),
    }
}

fn as_text<'a>(object: &'a Value, key: &str) -> Result<&'a str, CallError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or(CallError::Unavailable)
}

fn skills_page(source: &impl Source, params: &Map<String, Value>) -> Result<Value, CallError> {
    let cursor = optional_cursor(params, "invalid page cursor")?;
    if cursor.is_some_and(|cursor| !valid_name(cursor)) {
        return Err(usage("invalid page cursor"));
    }
    let rows = source.list()?;
    let mut candidates = Vec::new();
    for row in &rows {
        let name = as_text(row, "name")?;
        if cursor.is_none_or(|cursor| name > cursor) {
            candidates.push((name, as_text(row, "latest_reviewed")?));
        }
    }
    let mut entries = Vec::new();
    for &(name, version) in candidates.iter().take(PAGE_SIZE) {
        match load(source, name, version, Projection::Skills) {
            Ok(skill) => entries.push(skill.entry),
            Err(CallError::NotFound) => {}
            Err(err) => return Err(err),
        }
    }
    let mut result = json!({"skills":entries});
    if candidates.len() > PAGE_SIZE {
        result["nextCursor"] = candidates[PAGE_SIZE - 1].0.into();
    }
    Ok(result)
}

fn resources_page(source: &impl Source, params: &Map<String, Value>) -> Result<Value, CallError> {
    let cursor = optional_cursor(params, "invalid resource cursor")?;
    let after = match cursor {
        None => None,
        Some(cursor) => Some(
            cursor
                .split_once('@')
                .filter(|(name, version)| valid_name(name) && valid_version(version))
                .ok_or_else(|| usage("invalid resource cursor"))?,
        ),
    };
    let rows = source.list()?;
    let mut candidates = Vec::new();
    for row in &rows {
        let name = as_text(row, "name")?;
        let versions = row["versions"].as_array().ok_or(CallError::Unavailable)?;
        for release in versions
            .iter()
            .filter(|release| release["status"] == "reviewed")
        {
            let version = as_text(release, "version")?;
            if after.is_none_or(|cursor| (name, version) > cursor) {
                candidates.push((name, version));
            }
        }
    }
    candidates.sort_unstable();
    let mut resources = Vec::new();
    for &(name, version) in candidates.iter().take(RESOURCE_PAGE) {
        match load(source, name, version, Projection::Resources) {
            Ok(skill) => {
                // Python iterates sorted raw manifest paths, not encoded URI
                // sort order. Follow the already ordered entries.
                for resource in skill.entry["resources"]
                    .as_array()
                    .ok_or(CallError::Unavailable)?
                {
                    let uri = as_text(resource, "uri")?;
                    let path = skill.paths.get(uri).ok_or(CallError::Unavailable)?;
                    let mut summary = json!({"uri":uri,"name":path,"mimeType":mime(path)});
                    if skill.entry["uri"] == uri {
                        summary["name"] = name.into();
                        summary["description"] = skill.description.as_str().into();
                    }
                    resources.push(summary);
                }
            }
            Err(CallError::NotFound) => {}
            Err(err) => return Err(err),
        }
    }
    let mut result = json!({"resources":resources});
    if candidates.len() > RESOURCE_PAGE {
        let (name, version) = candidates[RESOURCE_PAGE - 1];
        result["nextCursor"] = format!("{name}@{version}").into();
    }
    Ok(result)
}

fn project(
    source: &impl Source,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, CallError> {
    match method {
        "resources/templates/list" => return Ok(json!({"resourceTemplates":[]})),
        "skills/list" => return skills_page(source, params),
        "resources/list" => return resources_page(source, params),
        "skills/get" | "resources/read" => {}
        _ => return Err(usage("unsupported skills method")),
    }
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or(CallError::NotFound)?;
    let (version, name) = uri_parts(uri).ok_or(CallError::NotFound)?;
    if method == "skills/get" && uri != format!("{PREFIX}{version}/{name}/SKILL.md") {
        return Err(CallError::NotFound);
    }
    if method == "skills/get" {
        let skill = load(source, name, version, Projection::Skills)?;
        return Ok(json!({"skill":skill.entry}));
    }
    let skill = load(source, name, version, Projection::Resources)?;
    let path = skill.paths.get(uri).ok_or(CallError::NotFound)?;
    let file = skill.files.get(path).ok_or(CallError::Unavailable)?;
    let mime = mime(path);
    let mut data = json!({"uri":uri,"mimeType":mime});
    let text =
        if mime.starts_with("text/") || matches!(mime, "application/json" | "application/yaml") {
            std::str::from_utf8(&file.content).ok()
        } else {
            None
        };
    if let Some(text) = text {
        data["text"] = text.into();
    } else {
        data["blob"] = STANDARD.encode(&file.content).into();
    }
    Ok(json!({"contents":[data]}))
}

pub fn call(
    registry: &Registry,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, CallError> {
    project(registry, method, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::File;

    const CORE: &[u8] = b"---\nname: scalar-types\ndescription: YAML scalar fixture.\nmetadata: {on: yes, quoted: \"off\", date: 2026-01-01, pinned: \"012\"}\nexample: [true, false, null, 012, 0o12, 0x12, 1e2]\n---\nFixture instructions.\n";

    struct Fixture {
        files: Tree,
        reviewed: bool,
    }
    impl Source for Fixture {
        fn release(&self, _: &str, _: &str) -> Result<Value, CallError> {
            Ok(
                json!({"status":if self.reviewed {"reviewed"} else {"withdrawn"},"digest":package::tree_digest(&self.files)}),
            )
        }
        fn package(&self, _: &str, _: &str) -> Result<Vec<u8>, CallError> {
            package::pack(&self.files).map_err(|_| CallError::Unavailable)
        }
        fn list(&self) -> Result<Vec<Value>, CallError> {
            Ok(vec![
                json!({"name":"scalar-types","latest_reviewed":"1.0.0",
                "versions":[{"version":"1.0.0","status":"reviewed"}]}),
            ])
        }
    }

    fn select(uri: &str) -> Map<String, Value> {
        Map::from_iter([("uri".into(), Value::String(uri.into()))])
    }

    fn integer(text: &str) -> Result<Value, ()> {
        super::integer(text, Projection::Skills)?.into_json()
    }

    fn scalar(text: String, style: TScalarStyle, tag: Option<&Tag>) -> Result<Value, ()> {
        super::scalar(text, style, tag, Projection::Skills)?.into_json()
    }

    fn core_frontmatter(data: &[u8]) -> Result<Value, ()> {
        super::core_frontmatter(data, Projection::Skills)?.into_json()
    }

    #[test]
    fn core_integer_bounds_are_exact_and_never_round_or_stringify() {
        assert_eq!(
            integer("18_446_744_073_709_551_615").unwrap(),
            json!(u64::MAX)
        );
        assert_eq!(
            integer("-9_223_372_036_854_775_808").unwrap(),
            json!(i64::MIN)
        );
        assert!(integer("18446744073709551616").is_err());
        assert!(integer("-9223372036854775809").is_err());
        assert_eq!(integer("١_٢٣٤").unwrap(), json!(1234));
        assert_eq!(integer("0x١f ").unwrap(), json!(31));
        assert!(integer("¹").is_err());
        assert!(integer("1__000").is_err());
        assert!(integer("0x__ff").is_err());
    }

    #[test]
    fn core_tagged_float_uses_python_constructor_but_rejects_non_finite_json() {
        let tag = Tag {
            handle: YAML_TAG.into(),
            suffix: "float".into(),
        };
        let tagged = |s: &str| scalar(s.into(), TScalarStyle::SingleQuoted, Some(&tag));
        assert_eq!(tagged(" 1_250.5 ").unwrap(), json!(1250.5));
        assert_eq!(tagged("-0:12.5").unwrap(), json!(-12.5));
        assert_eq!(
            tagged("-0.0").unwrap().as_f64().unwrap().to_bits(),
            (-0.0_f64).to_bits()
        );
        assert!(tagged(".inf").is_err());
        assert!(tagged(".nan").is_err());
        assert_eq!(
            scalar("0:12.5".into(), TScalarStyle::Plain, None).unwrap(),
            json!("0:12.5")
        );
    }

    #[test]
    fn yaml_pairs_are_arrays_not_maps() {
        let metadata =
            |yaml: &str| core_frontmatter(format!("---\nmetadata: {yaml}\n---\n").as_bytes());
        assert_eq!(
            metadata("!!pairs [{a: 1}, {a: 2}, {3: true}]").unwrap(),
            json!({"metadata":[["a",1],["a",2],[3,true]]})
        );
        assert_eq!(
            metadata("!!omap [{z: 0}, {a: 1}]").unwrap(),
            json!({"metadata":[["z",0],["a",1]]})
        );
        assert!(metadata("!!pairs [{a: 1, b: 2}]").is_err());
        assert!(metadata("!!omap [text]").is_err());
        assert!(metadata("{3: true}").is_err());
    }

    #[test]
    fn recognizes_common_resource_types_without_decompressing_them() {
        for (path, mime_type) in [
            ("docs/manual.epub", "application/epub+zip"),
            ("docs/nested/archive.tar.gz", "application/x-tar"),
            ("docs/short.tgz", "application/x-tar"),
            ("assets/icon.SVGZ", "image/svg+xml"),
            ("assets/header.woff2", "font/woff2"),
            ("assets/fixture.WASM", "application/wasm"),
            ("assets/archive.gz", "application/octet-stream"),
            ("docs.v1/README", "application/octet-stream"),
            ("assets/.json", "application/octet-stream"),
            ("assets/.json.gz", "application/octet-stream"),
            ("assets/...js", "application/octet-stream"),
            ("assets/.hidden.js", "text/javascript"),
            ("assets/.MD", "text/markdown"),
            ("assets/app.WEBMANIFEST", "application/manifest+json"),
            ("references/captions.vtt.gz", "text/vtt"),
            ("references/captions.srt", "text/plain"),
            ("references/overview.rst", "text/prs.fallenstein.rst"),
            ("references/change.PATCH", "text/x-diff"),
            ("assets/photo.HEIC", "image/heic"),
            ("assets/photo.heif", "image/heif"),
            ("assets/audio.oga", "audio/ogg"),
            ("assets/video.ogv", "video/ogg"),
            ("assets/audio.aac", "audio/aac"),
            ("assets/app.apk", "application/vnd.android.package-archive"),
            ("assets/archive.7z", "application/x-7z-compressed"),
            ("assets/archive.tz", "application/x-tar"),
        ] {
            assert_eq!(mime(path), mime_type, "{path}");
        }
    }

    #[test]
    fn python_core_values_and_manifest_bound_resources() {
        assert_eq!(
            core_frontmatter(CORE).unwrap(),
            json!({
                "name":"scalar-types", "description":"YAML scalar fixture.",
                "metadata":{"on":"yes","quoted":"off","date":"2026-01-01","pinned":"012"},
                "example":[true,false,null,12,10,18,100.0],
            })
        );
        let fixture = Fixture {
            files: Tree::from([
                (
                    "SKILL.md".into(),
                    File {
                        content: CORE.to_vec(),
                        executable: false,
                    },
                ),
                (
                    "refs/é %.md".into(),
                    File {
                        content: b"guide\n".to_vec(),
                        executable: false,
                    },
                ),
                (
                    "assets/sample.bin".into(),
                    File {
                        content: vec![0xff, 0],
                        executable: false,
                    },
                ),
            ]),
            reviewed: true,
        };
        let root = "skill://versions/1.0.0/scalar-types/";
        let listed = project(&fixture, "skills/list", &Map::new()).unwrap();
        let direct = project(&fixture, "skills/get", &select(&format!("{root}SKILL.md"))).unwrap();
        assert_eq!(listed["skills"][0], direct["skill"]);
        let guide = format!("{root}refs/%C3%A9%20%25.md");
        assert_eq!(
            project(&fixture, "resources/read", &select(&guide)).unwrap()["contents"][0]["text"],
            "guide\n"
        );
        let binary = format!("{root}assets/sample.bin");
        assert_eq!(
            project(&fixture, "resources/read", &select(&binary)).unwrap()["contents"][0]["blob"],
            "/wA="
        );
        let fixture = Fixture {
            reviewed: false,
            ..fixture
        };
        assert!(matches!(
            project(&fixture, "resources/read", &select(&guide)),
            Err(CallError::NotFound)
        ));
    }

    #[test]
    fn raw_resources_keep_review_and_manifest_checks_with_large_integers() {
        fn fixture(frontmatter: &str, reviewed: bool) -> Fixture {
            Fixture {
                files: Tree::from([
                    (
                        "SKILL.md".into(),
                        File {
                            content: format!("---\n{frontmatter}\n---\nInstruction.\n")
                                .into_bytes(),
                            executable: false,
                        },
                    ),
                    (
                        "references/guide.md".into(),
                        File {
                            content: b"Guide.\n".to_vec(),
                            executable: false,
                        },
                    ),
                ]),
                reviewed,
            }
        }

        let root = "skill://versions/1.0.0/scalar-types/";
        let skill = select(&format!("{root}SKILL.md"));
        let guide = select(&format!("{root}references/guide.md"));
        let missing = select(&format!("{root}references/missing.md"));
        let large = "name: scalar-types\ndescription: Fixture\nmetadata: [18446744073709551616, -9223372036854775809, 0x10000000000000000]";
        let reviewed = fixture(large, true);
        assert_eq!(
            project(&reviewed, "skills/list", &Map::new()).unwrap()["skills"],
            json!([])
        );
        assert!(matches!(
            project(&reviewed, "skills/get", &skill),
            Err(CallError::NotFound)
        ));
        let resources = project(&reviewed, "resources/list", &Map::new()).unwrap();
        assert_eq!(resources["resources"].as_array().unwrap().len(), 2);
        assert_eq!(resources["resources"][0]["description"], "Fixture");
        assert_eq!(
            project(&reviewed, "resources/read", &skill).unwrap()["contents"][0]["text"],
            std::str::from_utf8(&reviewed.files["SKILL.md"].content).unwrap()
        );
        assert_eq!(
            project(&reviewed, "resources/read", &guide).unwrap()["contents"][0]["text"],
            "Guide.\n"
        );
        assert!(matches!(
            project(&reviewed, "resources/read", &missing),
            Err(CallError::NotFound)
        ));

        let too_large = format!("{large}\nwide: {}", "9".repeat(4301));
        let aliased_over_limit = format!(
            "{large}\nwide: &wide {}\nrepeat: [{}]",
            "9".repeat(4300),
            vec!["*wide"; 64].join(",")
        );
        for denied in [
            fixture(large, false),
            fixture(
                &format!("{large}\nunsupported: {{18446744073709551616: key}}"),
                true,
            ),
            fixture(&format!("{large}\nunsupported: .nan"), true),
            fixture(
                "name: scalar-types\ndescription: 18446744073709551616",
                true,
            ),
            fixture(&too_large, true),
            fixture(&aliased_over_limit, true),
        ] {
            assert_eq!(
                project(&denied, "resources/list", &Map::new()).unwrap()["resources"],
                json!([])
            );
            assert!(matches!(
                project(&denied, "resources/read", &guide),
                Err(CallError::NotFound)
            ));
        }
    }
}
