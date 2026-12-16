//! Ordering keys for names already recorded by the Python registry.
//!
//! The legacy grammar is not safe to use as an admission policy for new
//! releases. Callers must retain the original spelling for exact lookup; the
//! normalized order key is never a path or a version to write to a record.

use crate::version::{Version, VersionError};

/// A sortable key for Python `package.parse_version(recorded=True)`.
///
/// Numeric equality does not imply identical spellings. This key intentionally
/// does not implement Display or expose the normalized spelling.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct RecordedVersion(Version);

// Unicode 15.0 decimal zeros (General Category Nd, decimal value 0), as in
// the Python 3.12 interpreter used by Skillstore's Linux qualification.
// Every listed zero begins a contiguous block of ten decimal digits. This
// explicit baseline avoids treating all Unicode numeric characters as Nd.
// Older/newer CPython Unicode databases may recognize a different set.
// Python's configurable decimal-string conversion limit is not imposed:
// the strict order key compares digit strings, without fixed-width arithmetic.
const DECIMAL_ZEROS: &[u32] = &[
    0x0030, 0x0660, 0x06F0, 0x07C0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6,
    0x0D66, 0x0DE6, 0x0E50, 0x0ED0, 0x0F20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80,
    0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0,
    0xFF10, 0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0,
    0x11650, 0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0, 0x11F50, 0x16A60,
    0x16AC0, 0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0,
    0x1E950, 0x1FBF0,
];

pub(crate) fn decimal(c: char) -> Option<char> {
    if c.is_ascii_digit() {
        return Some(c);
    }
    let point = u32::from(c);
    let i = DECIMAL_ZEROS
        .partition_point(|&zero| zero <= point)
        .checked_sub(1)?;
    let digit = point - DECIMAL_ZEROS[i];
    if digit < 10 {
        Some(char::from(b'0' + digit as u8))
    } else {
        None
    }
}

fn component(output: &mut String, raw: &str) -> Result<(), VersionError> {
    // The first digit and lone zero in Python's legacy regex are ASCII.
    if raw == "0" {
        output.push('0');
        return Ok(());
    }
    let mut chars = raw.chars();
    let Some(first @ '1'..='9') = chars.next() else {
        return Err(VersionError::Syntax);
    };
    output.push(first);
    for c in chars {
        output.push(decimal(c).ok_or(VersionError::Syntax)?);
    }
    Ok(())
}

impl RecordedVersion {
    pub fn parse(input: &str) -> Result<Self, VersionError> {
        // Python's anchored match uses $, which also matches immediately
        // before a single final ASCII LF. It does not strip CR or whitespace.
        let input = input.strip_suffix('\n').unwrap_or(input);
        let (core, pre) = input
            .split_once('-')
            .map_or((input, None), |(core, pre)| (core, Some(pre)));
        let mut numbers = core.split('.');
        let mut normalized = String::with_capacity(input.len());
        for i in 0..3 {
            if i != 0 {
                normalized.push('.');
            }
            component(&mut normalized, numbers.next().ok_or(VersionError::Syntax)?)?;
        }
        if numbers.next().is_some() {
            return Err(VersionError::Syntax);
        }
        if let Some(pre) = pre {
            normalized.push('-');
            normalized.push_str(pre);
        }
        Version::parse(&normalized).map(Self)
    }

    pub fn is_prerelease(&self) -> bool {
        self.0.is_prerelease()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_legacy_surface_does_not_change_strict_admission() {
        for (input, canonical) in [
            ("1.2.3\n", "1.2.3"),
            ("1\u{0662}.1\u{ff13}.9\u{1d7cf}-rc.2\n", "12.13.91-rc.2"),
            ("1\u{0660}4.2.3-007a", "104.2.3-007a"),
        ] {
            assert_eq!(
                RecordedVersion::parse(input),
                RecordedVersion::parse(canonical),
                "{input:?}"
            );
            assert_eq!(Version::parse(input), Err(VersionError::Syntax));
        }
        for value in [
            "",
            "١.2.3",
            "0١.2.3",
            "1.٠.3",
            "1.2.3\n\n",
            "1.2.3\r\n",
            "1.2.3\u{2028}",
            "1.2.3 ",
            " 1.2.3",
            "1².2.3",
            "1Ⅲ.2.3",
            "1.2.3-rc.١",
            "1.2.3+meta",
            "1.2.3-",
            "1٠4.2.3-007a.+",
        ] {
            assert_eq!(
                RecordedVersion::parse(value),
                Err(VersionError::Syntax),
                "{value:?}"
            );
        }
        for value in ["1.2.3-01\n", "1.2.3-rc..1", "1.2.3-."] {
            assert_eq!(
                RecordedVersion::parse(value),
                Err(VersionError::PrereleaseIdentifier),
                "{value:?}"
            );
        }
    }

    #[test]
    fn decimal_digit_blocks_cover_the_pinned_unicode_oracle() {
        for &zero in DECIMAL_ZEROS {
            for i in 0..10 {
                let point = char::from_u32(zero + i).unwrap();
                let native = format!("1{point}.0.0");
                let canonical = format!("1{i}.0.0");
                assert_eq!(
                    RecordedVersion::parse(&native),
                    RecordedVersion::parse(&canonical)
                );
            }
        }
    }

    #[test]
    fn ordering_matches_python_numeric_and_prerelease_keys() {
        let ascending = [
            "1.0.0-1",
            "1.0.0-2.9",
            "1.0.0-2.10",
            "1.0.0-10",
            "1.0.0-Alpha",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0\n",
            "1.0.0",
            "1.2.0",
            "1.1٠.0",
            "9.0.0",
            "1２.0.0",
        ];
        let mut entries = ascending.iter().rev().copied().collect::<Vec<_>>();
        entries.sort_by_key(|v| RecordedVersion::parse(v).unwrap());
        let mut expected = ascending;
        // Stable sorting retains input order of equal comparison keys.
        expected.swap(7, 8);
        assert_eq!(entries, expected);
        assert!(RecordedVersion::parse("1.0.0-alpha\n")
            .unwrap()
            .is_prerelease());
        assert!(!RecordedVersion::parse("1.0.0\n").unwrap().is_prerelease());

        let long = format!("1{}.0.0", "９".repeat(5_000));
        let canonical = format!("1{}.0.0", "9".repeat(5_000));
        let shorter = format!("9{}.0.0", "9".repeat(4_999));
        assert_eq!(
            RecordedVersion::parse(&long),
            RecordedVersion::parse(&canonical)
        );
        assert!(RecordedVersion::parse(&shorter).unwrap() < RecordedVersion::parse(&long).unwrap());
    }
}
