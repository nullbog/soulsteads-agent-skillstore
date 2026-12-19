//! Strict version syntax for new releases (not the legacy recorded-version parser).
use std::cmp::Ordering;
use std::{error, fmt};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionError {
    Syntax,
    PrereleaseIdentifier,
}

impl fmt::Display for VersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Syntax => "expected MAJOR.MINOR.PATCH[-prerelease]",
            Self::PrereleaseIdentifier => {
                "prerelease identifiers must be nonempty and numeric identifiers cannot have leading zeros"
            }
        })
    }
}

impl error::Error for VersionError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Decimal(String);

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .len()
            .cmp(&other.0.len())
            .then_with(|| self.0.cmp(&other.0))
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    Numeric(Decimal),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Release {
    Prerelease(Vec<Identifier>),
    Stable,
}

/// A comparison key for the Python CLI's strict (new release) version format.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([Decimal; 3], Release);

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn leading_zero(s: &str) -> bool {
    s.len() > 1 && s.starts_with('0')
}

impl Version {
    pub fn parse(input: &str) -> Result<Self, VersionError> {
        let (core, pre) = match input.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (input, None),
        };
        let core: Vec<_> = core.split('.').collect();
        let [major, minor, patch] = core.as_slice() else {
            return Err(VersionError::Syntax);
        };
        let numbers = [*major, *minor, *patch];
        if numbers.iter().any(|n| !digits(n) || leading_zero(n)) {
            return Err(VersionError::Syntax);
        }
        let release = match pre {
            None => Release::Stable,
            Some(pre) => {
                if pre.is_empty()
                    || !pre
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
                {
                    return Err(VersionError::Syntax);
                }
                let identifiers = pre
                    .split('.')
                    .map(|part| {
                        if part.is_empty() || (digits(part) && leading_zero(part)) {
                            return Err(VersionError::PrereleaseIdentifier);
                        }
                        Ok(if digits(part) {
                            Identifier::Numeric(Decimal(part.into()))
                        } else {
                            Identifier::Text(part.into())
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Release::Prerelease(identifiers)
            }
        };
        Ok(Self(numbers.map(|n| Decimal(n.into())), release))
    }

    pub fn is_prerelease(&self) -> bool {
        matches!(self.1, Release::Prerelease(_))
    }
}
