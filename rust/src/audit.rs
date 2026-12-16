//! Hash compatibility for integer-only JSON audit events from the Python registry.
//!
//! This module does not open, append or recover a journal. Float formatting and
//! arbitrarily large JSON integers are not qualified; reject non-integer numbers.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{error, fmt, fmt::Write as _};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditError {
    NonObject,
    UnsupportedNumber,
}

impl fmt::Display for AuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NonObject => "audit entry must be a JSON object",
            Self::UnsupportedNumber => "audit number is outside the qualified integer format",
        })
    }
}

impl error::Error for AuditError {}

fn push_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ' '..='~' => out.push(ch),
            _ => {
                let mut buffer = [0u16; 2];
                for unit in ch.encode_utf16(&mut buffer) {
                    write!(out, "\\u{unit:04x}").expect("writing to String is infallible");
                }
            }
        }
    }
    out.push('"');
}

fn push_value(value: &Value, out: &mut String, omit_hash: bool) -> Result<(), AuditError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) if n.is_i64() || n.is_u64() => out.push_str(&n.to_string()),
        Value::Number(_) => return Err(AuditError::UnsupportedNumber),
        Value::String(s) => push_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i != 0 {
                    out.push(',');
                }
                push_value(item, out, false)?;
            }
            out.push(']');
        }
        Value::Object(items) => {
            out.push('{');
            let mut fields = items
                .iter()
                .filter(|(k, _)| !omit_hash || k.as_str() != "hash")
                .collect::<Vec<_>>();
            fields.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            for (i, (k, v)) in fields.into_iter().enumerate() {
                if i != 0 {
                    out.push(',');
                }
                push_string(k, out);
                out.push(':');
                push_value(v, out, false)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Return the lowercase SHA-256 of the Python-style canonical body.
pub fn entry_hash(entry: &Value) -> Result<String, AuditError> {
    if !entry.is_object() {
        return Err(AuditError::NonObject);
    }
    let mut body = String::new();
    push_value(entry, &mut body, true)?;
    Ok(format!("{:x}", Sha256::digest(body.as_bytes())))
}
