//! Bounded, native YAML reader for the Python package validator's frontmatter.
//!
//! yaml-rust2 is used only for syntax and events. Its normal Core-schema
//! loader does not use the same scalar resolver as PyYAML SafeLoader.
//! Compatibility limits here are explicit: resource-heavy documents are
//! rejected, and some uncommon scalar key representations and parser
//! diagnostics can differ.
//! The separate MCP YAML 1.2 projection is not implemented by this reader.

use base64::{
    alphabet::STANDARD,
    engine::{general_purpose::GeneralPurpose, DecodePaddingMode},
    Engine,
};
use num_bigint::BigInt;
use num_traits::FromPrimitive;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use yaml_rust2::parser::{Event, Parser, Tag};
use yaml_rust2::scanner::{Scanner, TScalarStyle, Token, TokenType};

type Id = usize;
const MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_TOKENS: usize = 150_000;
const MAX_DEPTH: usize = 100;
const MAX_MERGE_ENTRIES: usize = 400_000;
const TAG_PREFIX: &str = "tag:yaml.org,2002:";

#[derive(Debug)]
enum Atom {
    Str(String),
    Bool(bool),
    Binary(Vec<u8>),
    Int(BigInt),
    Float(f64),
    Null,
    Timestamp(String),
    Merge,
    Value,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Map,
    Set,
    Seq,
    Ordered,
    Pairs,
}
#[derive(Debug)]
enum Node {
    Scalar(Atom),
    Collection(Container, Vec<Id>),
}

pub(crate) struct Frontmatter {
    graph: Vec<Node>,
    root: Vec<(Id, Id)>,
}
#[derive(Clone, Copy)]
pub(crate) struct ValueRef<'a>(&'a Node);
impl<'a> ValueRef<'a> {
    pub(crate) fn as_str(self) -> Option<&'a str> {
        match self.0 {
            Node::Scalar(Atom::Str(value)) => Some(value),
            _ => None,
        }
    }
    pub(crate) fn is_mapping(self) -> bool {
        matches!(self.0, Node::Collection(Container::Map, _))
    }
    pub(crate) fn is_sequence(self) -> bool {
        matches!(
            self.0,
            Node::Collection(Container::Seq | Container::Ordered | Container::Pairs, _)
        )
    }
}
impl Frontmatter {
    pub(crate) fn get(&self, key: &str) -> Option<ValueRef<'_>> {
        self.root.iter().find_map(|&(k, v)| {
            (ValueRef(&self.graph[k]).as_str() == Some(key)).then_some(ValueRef(&self.graph[v]))
        })
    }
    pub(crate) fn keys(&self) -> impl Iterator<Item = String> + '_ {
        self.root.iter().map(|&(k, _)| match &self.graph[k] {
            Node::Scalar(Atom::Str(s) | Atom::Timestamp(s)) => s.clone(),
            Node::Scalar(Atom::Binary(v)) => binary_repr(v),
            Node::Scalar(Atom::Bool(v)) => if *v { "True" } else { "False" }.into(),
            Node::Scalar(Atom::Int(v)) => v.to_string(),
            Node::Scalar(Atom::Float(v)) if v.is_nan() => "nan".into(),
            Node::Scalar(Atom::Float(v)) if v.is_infinite() => {
                if v.is_sign_negative() { "-inf" } else { "inf" }.into()
            }
            Node::Scalar(Atom::Float(v)) => format!("{v:?}"),
            Node::Scalar(Atom::Value) => "=".into(),
            Node::Scalar(Atom::Null) => "None".into(),
            _ => unreachable!("only hashable keys survive construction"),
        })
    }
}

fn binary_scalar(text: &str) -> Result<Vec<u8>, String> {
    if !text.is_ascii() {
        return Err(yaml_error("failed to convert base64 data into ascii"));
    }
    // PyYAML's safe constructor calls b64decode(validate=False). Existing
    // valid metadata can contain whitespace or other ignored ASCII. A complete
    // padded group ends the encoding; incomplete groups still fail.
    let mut symbols = Vec::with_capacity(text.len());
    let mut pads = 0;
    for byte in text.bytes() {
        match byte {
            b'=' if symbols.len() % 4 >= 2 => {
                pads += 1;
                if symbols.len() % 4 + pads == 4 {
                    break;
                }
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => {
                symbols.push(byte);
                pads = 0;
            }
            _ => {}
        }
    }
    if symbols.len() % 4 != 0 && symbols.len() % 4 + pads != 4 {
        return Err(yaml_error("failed to decode base64 data"));
    }
    const DECODER: GeneralPurpose = GeneralPurpose::new(
        &STANDARD,
        base64::engine::general_purpose::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireNone),
    );
    DECODER
        .decode(symbols)
        .map_err(|_| yaml_error("failed to decode base64 data"))
}

fn binary_repr(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = format!("b{quote}");
    for &byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b' '..=b'~' => {
                if char::from(byte) == quote {
                    out.push('\\');
                }
                out.push(char::from(byte));
            }
            _ => write!(&mut out, "\\x{byte:02x}").expect("writing to a string cannot fail"),
        }
    }
    out.push(quote);
    out
}

fn yaml_error(detail: impl std::fmt::Display) -> String {
    format!("SKILL.md frontmatter is not valid YAML: {detail}")
}
fn regex(cache: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cache.get_or_init(|| Regex::new(pattern).expect("static YAML resolver"))
}
fn implicit(s: &str) -> &'static str {
    static FLOAT: OnceLock<Regex> = OnceLock::new();
    static INT: OnceLock<Regex> = OnceLock::new();
    if matches!(s, "yes" | "Yes" | "YES" | "no" | "No" | "NO" |
        "true" | "True" | "TRUE" | "false" | "False" | "FALSE" |
        "on" | "On" | "ON" | "off" | "Off" | "OFF") {
        "bool"
    } else if matches!(s, "" | "~" | "null" | "Null" | "NULL") {
        "null"
    } else if s == "<<" {
        "merge"
    } else if s == "=" {
        "value"
    } else if regex(&FLOAT, r"\A(?:[-+]?[0-9][0-9_]*\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\z").is_match(s) {
        "float"
    } else if regex(&INT, r"\A(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)\z").is_match(s) {
        "int"
    } else if timestamp_pattern().is_match(s) {
        "timestamp"
    } else {
        "str"
    }
}
fn timestamp_pattern() -> &'static Regex {
    static TIMESTAMP: OnceLock<Regex> = OnceLock::new();
    regex(
        &TIMESTAMP,
        r"\A(?:[0-9]{4}-[0-9]{2}-[0-9]{2}|[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}(?:[Tt]|[ \t]+)[0-9]{1,2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9]{1,2}(?::[0-9]{2})?))?)\z",
    )
}
fn timestamp(s: &str) -> Result<String, String> {
    static TIMESTAMP: OnceLock<Regex> = OnceLock::new();
    let re = regex(
        &TIMESTAMP,
        r"\A([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})(?:(?:[Tt]|[ \t]+)([0-9]{1,2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]*))?(?:[ \t]*(Z|([-+])([0-9]{1,2})(?::([0-9]{2}))?))?)?\z",
    );
    let c = re
        .captures(s)
        .ok_or_else(|| yaml_error("invalid timestamp"))?;
    let number = |i: usize| {
        c.get(i)
            .map_or(0, |m| m.as_str().parse::<u32>().unwrap_or(0))
    };
    let (y, m, d) = (number(1), number(2), number(3));
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    if !(1..=9999).contains(&y) {
        return Err("year 0 is out of range".into());
    }
    if days == 0 {
        return Err("month must be in 1..12".into());
    }
    if d == 0 || d > days {
        return Err("day is out of range for month".into());
    }
    let mut result = format!("{y:04}-{m:02}-{d:02}");
    if c.get(4).is_some() {
        let (h, min, sec) = (number(4), number(5), number(6));
        if h > 23 {
            return Err("hour must be in 0..23".into());
        }
        if min > 59 {
            return Err("minute must be in 0..59".into());
        }
        if sec > 59 {
            return Err("second must be in 0..59".into());
        }
        result.push_str(&format!(" {h:02}:{min:02}:{sec:02}"));
        if let Some(fraction) = c.get(7) {
            let f = fraction.as_str();
            let micros = format!("{:0<6}", &f[..f.len().min(6)]);
            if micros != "000000" {
                result.push_str(&format!(".{micros}"));
            }
        }
        if let Some(tz) = c.get(8) {
            let minutes = number(10) * 60 + number(11);
            if minutes >= 24 * 60 {
                return Err(yaml_error("timezone offset must be less than 24 hours"));
            }
            let sign = if minutes == 0 || tz.as_str() == "Z" {
                "+"
            } else {
                &c[9]
            };
            result.push_str(&format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
        }
    }
    Ok(result)
}
fn parse_int(s: &str) -> Option<BigInt> {
    let clean = s.replace('_', "");
    // Stay within the bounded decimal conversion budget of the validator.
    const MAX_INTEGER_BYTES: usize = 4096;
    if clean.len() > MAX_INTEGER_BYTES {
        return None;
    }
    let (negative, value) = if let Some(tail) = clean.strip_prefix('-') {
        (true, tail)
    } else {
        (false, clean.strip_prefix('+').unwrap_or(&clean))
    };
    let parse = |v: &str, radix| {
        let v = v.trim();
        if v.is_empty() || v.starts_with(['+', '-']) {
            None
        } else {
            let v: String = v.chars().map(normalize_decimal).collect();
            BigInt::parse_bytes(v.as_bytes(), radix)
        }
    };
    let number = if value == "0" {
        BigInt::from(0)
    } else if let Some(v) = value.strip_prefix("0b") {
        parse(v, 2)?
    } else if let Some(v) = value.strip_prefix("0x") {
        parse(v, 16)?
    } else if let Some(v) = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
    {
        // Explicit YAML 1.1 integer tags use PyYAML's int(value, 8)
        // fallback for an octal prefix. Plain 0o… is still a string.
        parse(v, 8)?
    } else if let Some(v) = value.strip_prefix('0') {
        parse(v, 8)?
    } else if value.contains(':') {
        value.split(':').try_fold(BigInt::from(0), |out, part| {
            Some(out * 60 + parse(part, 10)?)
        })?
    } else {
        parse(value, 10)?
    };
    Some(if negative { -number } else { number })
}
fn normalize_decimal(ch: char) -> char {
    crate::recorded_version::decimal(ch).unwrap_or(ch)
}

// Both the legacy package loader and the Core MCP loader use PyYAML's
// float constructor. They differ only in when they infer a float tag.
pub(crate) fn parse_float(s: &str) -> Option<f64> {
    let raw: String = s
        .chars()
        .filter(|&ch| ch != '_')
        .map(|ch| normalize_decimal(ch).to_ascii_lowercase())
        .collect();
    let (sign, value) = if let Some(value) = raw.strip_prefix('-') {
        (-1.0, value)
    } else {
        (1.0, raw.strip_prefix('+').unwrap_or(&raw))
    };
    let number = match value {
        ".inf" => f64::INFINITY,
        ".nan" => f64::NAN,
        v if v.contains(':') => {
            let mut base = 1.0;
            let mut total = 0.0;
            // Match Python's addition order to preserve its rounding.
            for part in v.rsplit(':') {
                total += part.trim().parse::<f64>().ok()? * base;
                base *= 60.0;
            }
            total
        }
        v => v.trim().parse().ok()?,
    };
    Some(number * sign)
}
fn tag_name(tag: Option<&Tag>) -> Result<Option<&str>, String> {
    let Some(t) = tag else {
        return Ok(None);
    };
    if t.handle.is_empty() && t.suffix == "!" {
        return Ok(None);
    }
    if t.handle == TAG_PREFIX {
        return Ok(Some(t.suffix.as_str()));
    }
    if let Some(name) = t
        .suffix
        .strip_prefix(TAG_PREFIX)
        .filter(|_| t.handle.is_empty())
    {
        return Ok(Some(name));
    }
    Err(yaml_error(format!(
        "could not determine a constructor for the tag '{}{}'",
        t.handle, t.suffix
    )))
}
fn scalar(text: String, style: TScalarStyle, tag: Option<&Tag>) -> Result<Node, String> {
    let name = tag_name(tag)?.unwrap_or_else(|| {
        if matches!(style, TScalarStyle::Plain)
            || tag.is_some_and(|t| t.handle.is_empty() && t.suffix == "!")
        {
            implicit(&text)
        } else {
            "str"
        }
    });
    let value = match name {
        "str" => Atom::Str(text),
        "null" => Atom::Null,
        "bool" => match text.to_ascii_lowercase().as_str() {
            "yes" | "on" | "true" => Atom::Bool(true),
            "no" | "off" | "false" => Atom::Bool(false),
            _ => return Err(yaml_error("invalid bool scalar")),
        },
        "int" => Atom::Int(
            parse_int(&text).ok_or_else(|| yaml_error("invalid or out-of-range integer"))?,
        ),
        "float" => {
            Atom::Float(parse_float(&text).ok_or_else(|| yaml_error("invalid float scalar"))?)
        }
        "timestamp" => Atom::Timestamp(timestamp(&text)?),
        "merge" => Atom::Merge,
        "value" => Atom::Value,
        "binary" => Atom::Binary(binary_scalar(&text)?),
        other => {
            return Err(yaml_error(format!(
                "unsupported tag '{TAG_PREFIX}{other}' for a scalar"
            )))
        }
    };
    Ok(Node::Scalar(value))
}
fn collection(mapping: bool, tag: Option<&Tag>) -> Result<Node, String> {
    let style = match (mapping, tag_name(tag)?) {
        (true, None | Some("map")) => Container::Map,
        (true, Some("set")) => Container::Set,
        (false, None | Some("seq")) => Container::Seq,
        (false, Some("omap")) => Container::Ordered,
        (false, Some("pairs")) => Container::Pairs,
        (_, Some(other)) => {
            return Err(yaml_error(format!(
                "unsupported tag '{TAG_PREFIX}{other}' for this collection"
            )))
        }
    };
    Ok(Node::Collection(style, Vec::new()))
}
#[derive(PartialEq, Eq, Hash)]
enum Key<'a> {
    Str(&'a str),
    Timestamp(&'a str),
    Binary(&'a [u8]),
    Int(BigInt),
    Float(u64),
    NaN(Id),
    Null,
}
fn key(node: &Node, id: Id) -> Result<Key<'_>, String> {
    Ok(match node {
        Node::Scalar(Atom::Str(s)) => Key::Str(s),
        Node::Scalar(Atom::Value) => Key::Str("="),
        Node::Scalar(Atom::Timestamp(s)) => Key::Timestamp(s),
        Node::Scalar(Atom::Binary(v)) => Key::Binary(v),
        Node::Scalar(Atom::Bool(v)) => Key::Int(BigInt::from(u8::from(*v))),
        Node::Scalar(Atom::Int(v)) => Key::Int(v.clone()),
        Node::Scalar(Atom::Float(v)) if v.is_nan() => Key::NaN(id),
        Node::Scalar(Atom::Float(v)) if v.is_finite() && v.fract() == 0.0 => {
            Key::Int(BigInt::from_f64(*v).expect("finite integer-valued f64"))
        }
        Node::Scalar(Atom::Float(v)) => Key::Float(v.to_bits()),
        Node::Scalar(Atom::Null) => Key::Null,
        _ => {
            return Err(yaml_error(
                "while constructing a mapping: found unhashable key",
            ))
        }
    })
}
type Pair = (Id, Id);
struct Resolver<'a> {
    graph: &'a [Node],
    done: HashMap<Id, Vec<Pair>>,
    visiting: HashSet<Id>,
    budget: usize,
}
impl Resolver<'_> {
    fn add<'a>(
        graph: &'a [Node],
        rows: &mut Vec<Pair>,
        positions: &mut HashMap<Key<'a>, usize>,
        (k, v): Pair,
    ) -> Result<(), String> {
        let key = key(&graph[k], k)?;
        if let Some(&position) = positions.get(&key) {
            rows[position].1 = v;
        } else {
            positions.insert(key, rows.len());
            rows.push((k, v));
        }
        Ok(())
    }
    fn map(&mut self, id: Id, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(yaml_error("mapping merge nesting limit exceeded"));
        }
        if self.done.contains_key(&id) {
            return Ok(());
        }
        if !self.visiting.insert(id) {
            return Err(yaml_error("cyclic mapping merge"));
        }
        let graph = self.graph;
        let Node::Collection(Container::Map | Container::Set, children) = &graph[id] else {
            return Err(yaml_error("expected a mapping for merging"));
        };
        let mut rows = Vec::new();
        let mut positions = HashMap::new();
        for pair in children.chunks_exact(2) {
            if !matches!(&graph[pair[0]], Node::Scalar(Atom::Merge)) {
                continue;
            }
            let one = [pair[1]];
            let sources: &[Id] = match &graph[pair[1]] {
                Node::Collection(Container::Map | Container::Set, _) => &one,
                Node::Collection(Container::Seq | Container::Ordered | Container::Pairs, src) => {
                    src
                }
                _ => {
                    return Err(yaml_error(
                        "expected a mapping or list of mappings for merging",
                    ))
                }
            };
            for &source in sources.iter().rev() {
                self.map(source, depth + 1)?;
                let inherited = &self.done[&source];
                self.budget = self
                    .budget
                    .checked_sub(inherited.len())
                    .ok_or_else(|| yaml_error("mapping merge limit exceeded"))?;
                for &pair in inherited {
                    Self::add(graph, &mut rows, &mut positions, pair)?;
                }
            }
        }
        for pair in children.chunks_exact(2) {
            if !matches!(&graph[pair[0]], Node::Scalar(Atom::Merge)) {
                self.budget = self
                    .budget
                    .checked_sub(1)
                    .ok_or_else(|| yaml_error("mapping merge limit exceeded"))?;
                Self::add(graph, &mut rows, &mut positions, (pair[0], pair[1]))?;
                if matches!(graph[pair[1]], Node::Scalar(Atom::Merge | Atom::Value)) {
                    return Err(yaml_error("invalid merge/value scalar as a mapping value"));
                }
            }
        }
        self.visiting.remove(&id);
        self.done.insert(id, rows);
        Ok(())
    }
}
fn add_child(
    graph: &mut [Node],
    stack: &[Id],
    root: &mut Option<Id>,
    child: Id,
) -> Result<(), String> {
    if let Some(&parent) = stack.last() {
        let Node::Collection(_, children) = &mut graph[parent] else {
            unreachable!()
        };
        children.push(child);
    } else if root.replace(child).is_some() {
        return Err(yaml_error("expected a single document"));
    }
    Ok(())
}
fn parse_yaml(text: &str) -> Result<Frontmatter, String> {
    if text.len() > MAX_BYTES {
        return Err(yaml_error("frontmatter byte limit exceeded"));
    }
    let mut scanner = Scanner::new(text.chars());
    let mut names = HashSet::new();
    let mut count = 0;
    while let Some(Token(_, token)) = scanner.next_token().map_err(yaml_error)? {
        count += 1;
        if count > MAX_TOKENS {
            return Err(yaml_error("frontmatter token limit exceeded"));
        }
        if let TokenType::Anchor(name) = token {
            if !names.insert(name.clone()) {
                return Err(yaml_error(format!("found duplicate anchor '{name}'")));
            }
        }
    }
    let mut parser = Parser::new_from_str(text);
    let mut graph = Vec::new();
    let mut stack = Vec::new();
    let mut anchors = HashMap::new();
    let mut root = None;
    let mut documents = 0;
    loop {
        let (event, _) = parser.next_token().map_err(yaml_error)?;
        let (node, anchor, push) = match event {
            Event::StreamStart => continue,
            Event::StreamEnd => break,
            Event::DocumentStart => {
                documents += 1;
                if documents > 1 {
                    return Err(yaml_error("expected a single document"));
                }
                continue;
            }
            Event::DocumentEnd => continue,
            Event::Scalar(text, style, id, tag) => (scalar(text, style, tag.as_ref())?, id, false),
            Event::MappingStart(id, tag) => (collection(true, tag.as_ref())?, id, true),
            Event::SequenceStart(id, tag) => (collection(false, tag.as_ref())?, id, true),
            Event::MappingEnd | Event::SequenceEnd => {
                stack.pop();
                continue;
            }
            Event::Alias(id) => {
                let child = *anchors
                    .get(&id)
                    .ok_or_else(|| yaml_error("unknown anchor"))?;
                add_child(&mut graph, &stack, &mut root, child)?;
                continue;
            }
            _ => return Err(yaml_error("unexpected parser event")),
        };
        let child = graph.len();
        graph.push(node);
        if anchor != 0 {
            anchors.insert(anchor, child);
        }
        add_child(&mut graph, &stack, &mut root, child)?;
        if push {
            stack.push(child);
            if stack.len() > MAX_DEPTH {
                return Err(yaml_error("frontmatter nesting limit exceeded"));
            }
        }
    }
    let mut resolve = Resolver {
        graph: &graph,
        done: HashMap::new(),
        visiting: HashSet::new(),
        budget: MAX_MERGE_ENTRIES,
    };
    for (id, node) in graph.iter().enumerate() {
        match node {
            Node::Collection(Container::Map | Container::Set, _) => resolve.map(id, 0)?,
            Node::Collection(Container::Ordered | Container::Pairs, children) => {
                if children.iter().any(|&c| !matches!(&graph[c], Node::Collection(Container::Map, pairs) if pairs.len() == 2)) {
                    return Err(yaml_error("expected a sequence of single-entry mappings"));
                }
            }
            Node::Collection(Container::Seq, children) => {
                if children.iter().any(|&c| matches!(&graph[c], Node::Scalar(Atom::Merge | Atom::Value))) {
                    return Err(yaml_error("invalid merge/value scalar as a sequence item"));
                }
            }
            _ => {}
        }
    }
    let Some(id) = root.filter(|id| matches!(&graph[*id], Node::Collection(Container::Map, _)))
    else {
        return Err("SKILL.md frontmatter must be a YAML mapping".into());
    };
    let effective = resolve.done.remove(&id).expect("resolved root mapping");
    Ok(Frontmatter {
        graph,
        root: effective,
    })
}

// Python splitlines() recognizes these separators in addition to LF and CRLF.
fn lines(text: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut indices = text.char_indices().peekable();
    while let Some((offset, c)) = indices.next() {
        if matches!(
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
        ) {
            result.push(&text[start..offset]);
            start = offset + c.len_utf8();
            if c == '\r' && indices.peek().is_some_and(|(_, c)| *c == '\n') {
                start += 1;
                indices.next();
            }
        }
    }
    if start < text.len() {
        result.push(&text[start..]);
    }
    result
}
pub(crate) fn parse_frontmatter(bytes: &[u8]) -> Result<(Frontmatter, String), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "SKILL.md is not valid UTF-8".to_string())?;
    let parts = lines(text.trim_start_matches('\u{feff}'));
    if parts.first().is_none_or(|line| line.trim() != "---") {
        return Err("SKILL.md must start with YAML frontmatter delimited by '---'".into());
    }
    let Some(end) = parts
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(i, line)| (line.trim() == "---").then_some(i))
    else {
        return Err("SKILL.md frontmatter is not closed with '---'".into());
    };
    Ok((
        parse_yaml(&parts[1..end].join("\n"))?,
        parts[end + 1..].join("\n"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(yaml: &str) -> Frontmatter {
        parse_frontmatter(format!("---\n{yaml}\n---\nBody\n").as_bytes())
            .unwrap()
            .0
    }
    #[test]
    fn binary_scalars_match_safe_loader_padding_and_ascii_handling() {
        for (encoded, decoded) in [
            ("YQ==", b"a".as_slice()),
            ("=YR= =ignored", b"a"),
            ("Y!WI=", b"ab"),
            ("YQ=I=", b"a\x02"),
            ("YWJj", b"abc"),
            ("-", b""),
        ] {
            assert_eq!(binary_scalar(encoded).unwrap(), decoded, "{encoded}");
        }
        for invalid in ["YQ", "YQ=", "Y", "YéQ=="] {
            assert!(binary_scalar(invalid).is_err());
        }
    }

    #[test]
    fn pyyaml_safe_loader_scalar_types_and_collection_shape() {
        let f = parse("name: demo\ndescription: 1e3\nlicense: 012\ncompatibility: 2026-01-02\nmetadata: {n: No, hops: 1:20}\nallowed-tools: [42, true, {}]");
        assert_eq!(f.get("description").unwrap().as_str(), Some("1e3"));
        assert_eq!(f.get("license").unwrap().as_str(), None);
        assert_eq!(f.get("compatibility").unwrap().as_str(), None);
        assert!(f.get("metadata").unwrap().is_mapping());
        assert!(f.get("allowed-tools").unwrap().is_sequence());
        assert_eq!(
            parse("description: !!str true")
                .get("description")
                .unwrap()
                .as_str(),
            Some("true")
        );
        assert_eq!(
            parse("description: \"yes\"")
                .get("description")
                .unwrap()
                .as_str(),
            Some("yes")
        );
        assert_eq!(
            parse("description: No")
                .get("description")
                .unwrap()
                .as_str(),
            None
        );
        assert_eq!(
            parse("description: YeS")
                .get("description")
                .unwrap()
                .as_str(),
            Some("YeS")
        );
    }
    #[test]
    fn ordering_merges_and_aliases_are_bounded() {
        let f = parse("first: &a {name: early, description: first}\nsecond: &b {name: late, description: second}\n<<: [*a,*b]\nname: wrong\nname: demo\nmetadata: &m {self: *m}\nlast: yep");
        assert_eq!(f.get("name").unwrap().as_str(), Some("demo"));
        assert_eq!(f.get("description").unwrap().as_str(), Some("first"));
        assert!(f.get("metadata").unwrap().is_mapping());
        assert_eq!(
            f.keys().collect::<Vec<_>>(),
            ["name", "description", "first", "second", "metadata", "last"]
        );
        assert_eq!(
            parse("\"<<\": {name: hidden}\nname: demo")
                .keys()
                .collect::<Vec<_>>(),
            ["<<", "name"]
        );
        assert_eq!(
            parse("true: x\n01: y\n'1': z").keys().collect::<Vec<_>>(),
            ["True", "1"]
        );
    }
    #[test]
    fn safe_failures_are_explicit() {
        for (bad, needle) in [
            ("a: &x first\nb: &x second", "duplicate anchor"),
            ("metadata: {x: !external value}", "constructor"),
            ("metadata: {[a,b]: value}", "unhashable key"),
            ("metadata: &x {<<: *x}", "cyclic mapping merge"),
            ("metadata: {<<: 2}", "expected a mapping"),
            ("metadata: {x: !!binary YQ}", "failed to decode base64 data"),
        ] {
            let input = format!("---\n{bad}\n---\n");
            assert!(
                parse_frontmatter(input.as_bytes())
                    .err()
                    .unwrap()
                    .contains(needle),
                "{bad}"
            );
        }
    }
    #[test]
    fn python_markdown_line_splitting_and_bom() {
        let (map, body) = parse_frontmatter(
            "\u{feff}---\r\nname: demo\r\n---\r\nA\u{85}B\u{2028}C\rD\u{b}E\n".as_bytes(),
        )
        .unwrap();
        assert_eq!(map.get("name").unwrap().as_str(), Some("demo"));
        assert_eq!(body, "A\nB\nC\nD\nE");
    }
}
