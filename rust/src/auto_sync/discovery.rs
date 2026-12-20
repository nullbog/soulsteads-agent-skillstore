//! Descriptor-bound inventory of one explicitly selected authored directory.

use super::{
    explicit_option, name_valid, open_directory, review_prefix_valid, same_stamp, valid_relative,
    Result, MAX_SKILLS,
};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Stat},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};

const MAX_DIRECTORY_ENTRIES: usize = 128;
const UNAVAILABLE: &str = "discovery-directory-unavailable";
const CHANGED: &str = "discovery-directory-changed";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    pub(super) directory: String,
    #[serde(default, deserialize_with = "explicit_option")]
    pub(super) review_prefix: Option<String>,
}

impl Policy {
    pub(super) fn valid(&self) -> bool {
        valid_relative(&self.directory, 7)
            && self
                .review_prefix
                .as_deref()
                .is_none_or(review_prefix_valid)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ledger {
    pub(super) directory: String,
    identity: [String; 2],
    pub(super) baseline: Vec<String>,
    pub(super) enrolled: Vec<String>,
}

impl Ledger {
    pub(super) fn valid(&self, enrolled_has_state: impl Fn(&str) -> bool) -> bool {
        fn valid_names(names: &[String], limit: usize) -> bool {
            names.len() <= limit
                && names.iter().all(|name| name_valid(name))
                && names.windows(2).all(|pair| pair[0] < pair[1])
        }
        valid_relative(&self.directory, 7)
            && self.identity.iter().all(|part| {
                !part.is_empty()
                    && part.len() <= 20
                    && (part == "0" || !part.starts_with('0'))
                    && part.bytes().all(|byte| byte.is_ascii_digit())
            })
            && valid_names(&self.baseline, MAX_DIRECTORY_ENTRIES)
            && valid_names(&self.enrolled, MAX_SKILLS)
            && self
                .enrolled
                .iter()
                .all(|name| self.baseline.binary_search(name).is_err() && enrolled_has_state(name))
    }

    pub(super) fn enrollment_path(&self, name: &str) -> String {
        format!("{}/{name}", self.directory)
    }

    pub(super) fn enrolled(&self, name: &str) -> bool {
        self.enrolled
            .binary_search_by(|entry| entry.as_str().cmp(name))
            .is_ok()
    }

    pub(super) fn enroll(&mut self, name: &str) {
        if let Err(index) = self
            .enrolled
            .binary_search_by(|entry| entry.as_str().cmp(name))
        {
            self.enrolled.insert(index, name.to_owned());
        }
    }
}

fn identity(stat: &Stat) -> [String; 2] {
    [stat.st_dev.to_string(), stat.st_ino.to_string()]
}

fn open(root: &Path, directory: &str, ledger: Option<&Ledger>) -> Result<(OwnedFd, Stat)> {
    if ledger.is_some_and(|ledger| ledger.directory != directory) {
        return Err(CHANGED);
    }
    let fd = open_directory(&root.join("skills").join(directory)).map_err(|_| UNAVAILABLE)?;
    let info = fs::fstat(&fd).map_err(|_| UNAVAILABLE)?;
    if info.st_uid != geteuid().as_raw() || info.st_mode & 0o022 != 0 {
        return Err(UNAVAILABLE);
    }
    if ledger.is_some_and(|ledger| ledger.identity != identity(&info)) {
        return Err(CHANGED);
    }
    Ok((fd, info))
}

pub(super) fn verify(root: &Path, configured: Option<&Policy>, ledger: &Ledger) -> Result<()> {
    let directory = configured.map_or(ledger.directory.as_str(), |policy| &policy.directory);
    open(root, directory, Some(ledger))?;
    Ok(())
}

pub(super) fn scan(
    root: &Path,
    policy: &Policy,
    current: Option<&Ledger>,
    prepare: bool,
) -> Result<(Option<Ledger>, BTreeSet<String>)> {
    let (fd, before) = open(root, &policy.directory, current)?;
    let mut names = BTreeSet::new();
    if prepare && current.is_some() {
        return Ok((None, names));
    }
    let mut entries = 0;
    for entry in fs::Dir::read_from(&fd).map_err(|_| UNAVAILABLE)? {
        let entry = entry.map_err(|_| UNAVAILABLE)?;
        let raw = entry.file_name();
        if matches!(raw.to_bytes(), b"." | b"..") {
            continue;
        }
        entries += 1;
        if entries > MAX_DIRECTORY_ENTRIES {
            return Err("discovery-directory-limit");
        }
        let Some(name) = raw.to_str().ok().filter(|name| name_valid(name)) else {
            continue;
        };
        if current.is_none() {
            names.insert(name.to_owned());
            continue;
        }
        let stat = fs::statat(&fd, raw, AtFlags::SYMLINK_NOFOLLOW).map_err(|error| {
            if error == Errno::NOENT {
                "unstable-file"
            } else {
                UNAVAILABLE
            }
        })?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            names.insert(name.to_owned());
        }
    }
    if !same_stamp(&before, &fs::fstat(&fd).map_err(|_| UNAVAILABLE)?) {
        return Err("unstable-file");
    }
    // Reopen the selected path before returning a first-time baseline.
    let (_, current_path) = open(root, &policy.directory, current)?;
    if identity(&current_path) != identity(&before) {
        return Err(CHANGED);
    }
    if current.is_none() {
        let ledger = Ledger {
            directory: policy.directory.clone(),
            identity: identity(&before),
            baseline: names.into_iter().collect(),
            enrolled: Vec::new(),
        };
        return Ok((Some(ledger), BTreeSet::new()));
    }
    Ok((None, names))
}
