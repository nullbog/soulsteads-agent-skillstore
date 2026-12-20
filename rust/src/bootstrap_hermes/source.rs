//! Descriptor-bound source reads. No profile files are written or executed.

use super::{framed_hash, valid_name, Failure, Observation, PreviewItem, Request, Result, Status};
use crate::{
    package::{self, File, Tree, MAX_FILES, MAX_FILE_BYTES, MAX_TOTAL_BYTES},
    validation,
};
use regex::bytes::Regex;
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, FileType, Mode, OFlags, Stat},
    io::Errno,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, CString},
    io::Read,
    path::Path,
    time::Instant,
};

const MAX_DEPTH: usize = 16;
const MAX_ENTRIES: usize = 4096;
const MAX_CANDIDATES: usize = 128;
const MAX_ACCEPTED_BYTES: usize = 64 * 1024 * 1024;
const SKILL: &str = "SKILL.md";
pub(super) const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
pub(super) const REGULAR_FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

pub(super) fn physical_directory(path: &Path) -> rustix::io::Result<OwnedFd> {
    let mut directory = fs::open("/", DIRECTORY, Mode::empty())?;
    for part in path.components().skip(1) {
        directory = fs::openat(&directory, part.as_os_str(), DIRECTORY, Mode::empty())?;
    }
    Ok(directory)
}

fn open_relative(root: &impl AsFd, relative: &str) -> rustix::io::Result<OwnedFd> {
    let mut current = fs::openat(root, ".", DIRECTORY, Mode::empty())?;
    for part in relative.split('/').filter(|p| !p.is_empty()) {
        current = fs::openat(&current, part, DIRECTORY, Mode::empty())?;
    }
    Ok(current)
}

fn identity(stat: &Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

pub(super) fn same_stamp(left: &Stat, right: &Stat) -> bool {
    identity(left) == identity(right)
        && left.st_mode == right.st_mode
        && left.st_nlink == right.st_nlink
        && left.st_uid == right.st_uid
        && left.st_gid == right.st_gid
        && left.st_size == right.st_size
        && left.st_mtime == right.st_mtime
        && left.st_mtime_nsec == right.st_mtime_nsec
        && left.st_ctime == right.st_ctime
        && left.st_ctime_nsec == right.st_ctime_nsec
}

pub(super) struct Source {
    profile_id: (u64, u64),
    skills: Option<(OwnedFd, (u64, u64))>,
}

impl Source {
    pub(super) fn open(path: &str) -> Result<Self> {
        let profile = physical_directory(Path::new(path)).map_err(|_| Failure::UnsafeSource)?;
        let profile_id = identity(&fs::fstat(&profile).map_err(|_| Failure::UnsafeSource)?);
        let skills = match fs::openat(&profile, "skills", DIRECTORY, Mode::empty()) {
            Ok(skills) => {
                let id = identity(&fs::fstat(&skills).map_err(|_| Failure::UnsafeSource)?);
                Some((skills, id))
            }
            Err(Errno::NOENT) => None,
            Err(_) => return Err(Failure::UnsafeSource),
        };
        Ok(Self { profile_id, skills })
    }

    pub(super) fn scope(&self, request: &Request) -> String {
        let (profile_dev, profile_ino) = self.profile_id;
        let (skills_dev, skills_ino) = self.skills.as_ref().map_or_else(
            || ("-".to_owned(), "-".to_owned()),
            |(_, (dev, ino))| (dev.to_string(), ino.to_string()),
        );
        framed_hash(
            "skillstore-bootstrap-scope-v1",
            &[
                &request.profile,
                &profile_dev.to_string(),
                &profile_ino.to_string(),
                &skills_dev,
                &skills_ino,
                &request.registry,
                &request.store_id,
                &request.owner,
            ],
        )
    }

    pub(super) fn verify(&self, path: &str) -> Result<()> {
        let current = Self::open(path).map_err(|_| Failure::ScopeChanged)?;
        if current.profile_id != self.profile_id
            || current.skills.as_ref().map(|(_, id)| *id) != self.skills.as_ref().map(|(_, id)| *id)
        {
            return Err(Failure::ScopeChanged);
        }
        Ok(())
    }

    pub(super) fn scan(
        &self,
        scope: &str,
        secret: &Regex,
        deadline: Instant,
        keep: &BTreeSet<&str>,
    ) -> Result<BTreeMap<String, Candidate>> {
        let Some((root, _)) = &self.skills else {
            return Ok(BTreeMap::new());
        };
        let mut scan = Scanner {
            scope,
            secret,
            deadline,
            keep,
            entries: 0,
            accepted_bytes: 0,
            candidates: BTreeMap::new(),
        };
        scan.categories(root, "", 0)?;
        let mut names = BTreeMap::<String, usize>::new();
        for item in scan.candidates.values() {
            if let Some(name) = &item.item.name {
                *names.entry(name.clone()).or_default() += 1;
            }
        }
        for item in scan.candidates.values_mut() {
            if item.item.name.as_ref().is_some_and(|name| names[name] > 1) {
                item.item.observation.status = Status::DuplicateName;
                item.tree = None;
            }
        }
        Ok(scan.candidates)
    }
}

pub(super) struct Candidate {
    pub(super) item: PreviewItem,
    pub(super) tree: Option<Tree>,
    path: String,
    probes: Vec<(String, Stat)>,
}

impl Candidate {
    pub(super) fn still_bound(&self, source: &Source, profile: &str) -> bool {
        if source.verify(profile).is_err() {
            return false;
        }
        let Some((skills, _)) = &source.skills else {
            return false;
        };
        let Ok(root) = open_relative(skills, &self.path) else {
            return false;
        };
        self.probes.iter().all(|(relative, before)| {
            let (parent, name) = relative.rsplit_once('/').unwrap_or(("", relative));
            if relative.is_empty() {
                return fs::fstat(&root).is_ok_and(|now| same_stamp(before, &now));
            }
            open_relative(&root, parent)
                .and_then(|dir| fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW))
                .is_ok_and(|now| same_stamp(before, &now))
        })
    }
}

struct Scanner<'a> {
    scope: &'a str,
    secret: &'a Regex,
    deadline: Instant,
    keep: &'a BTreeSet<&'a str>,
    entries: usize,
    accepted_bytes: usize,
    candidates: BTreeMap<String, Candidate>,
}

fn child_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn label(path: &str) -> Option<String> {
    (path.len() <= 192
        && path.split('/').all(|part| {
            part.len() <= 64
                && part
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
        }))
    .then(|| path.to_owned())
}

fn open_child(parent: &impl AsFd, name: &CStr, before: &Stat) -> rustix::io::Result<OwnedFd> {
    let fd = fs::openat(parent, name, DIRECTORY, Mode::empty())?;
    if !same_stamp(before, &fs::fstat(&fd)?) {
        return Err(Errno::STALE);
    }
    Ok(fd)
}

impl Scanner<'_> {
    fn child_names(&mut self, directory: &impl AsFd, depth: usize) -> Result<Option<Vec<CString>>> {
        if depth > MAX_DEPTH {
            return Err(Failure::InventoryLimit);
        }
        let mut names = Vec::new();
        let Ok(directory_entries) = fs::Dir::read_from(directory) else {
            return Ok(None);
        };
        for entry in directory_entries {
            if Instant::now() >= self.deadline {
                return Err(Failure::RegistryUnavailable);
            }
            let Ok(entry) = entry else {
                return Ok(None);
            };
            let raw = entry.file_name();
            if matches!(raw.to_bytes(), b"." | b"..") {
                continue;
            }
            self.entries += 1;
            if self.entries > MAX_ENTRIES {
                return Err(Failure::InventoryLimit);
            }
            raw.to_str().map_err(|_| Failure::UnsafeSource)?;
            names.push(raw.to_owned());
        }
        names.sort_unstable();
        Ok(Some(names))
    }

    fn candidate(&self, path: String, status: Status) -> Candidate {
        let relative_path = if self.secret.is_match(path.as_bytes()) {
            None
        } else {
            label(&path)
        };
        Candidate {
            item: PreviewItem {
                candidate_id: framed_hash(
                    "skillstore-bootstrap-candidate-v1",
                    &[self.scope, &path],
                ),
                name: None,
                relative_path,
                digest: None,
                file_count: None,
                total_bytes: None,
                observation: Observation::new(status),
            },
            tree: None,
            path,
            probes: Vec::new(),
        }
    }

    fn remember(&mut self, candidate: Candidate) -> Result<()> {
        if self.candidates.len() >= MAX_CANDIDATES {
            return Err(Failure::InventoryLimit);
        }
        self.candidates.insert(candidate.path.clone(), candidate);
        Ok(())
    }

    fn categories(&mut self, directory: &impl AsFd, prefix: &str, depth: usize) -> Result<()> {
        let before = fs::fstat(directory).map_err(|_| Failure::UnsafeSource)?;
        for raw in self
            .child_names(directory, depth)?
            .ok_or(Failure::UnsafeSource)?
        {
            let name = raw.to_str().map_err(|_| Failure::UnsafeSource)?;
            if name.starts_with('.') || name == "__pycache__" {
                continue;
            }
            let path = child_path(prefix, name);
            let info = fs::statat(directory, raw.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| Failure::UnsafeSource)?;
            match FileType::from_raw_mode(info.st_mode) {
                FileType::Directory => {
                    let child = open_child(directory, raw.as_c_str(), &info)
                        .map_err(|_| Failure::UnsafeSource)?;
                    match fs::statat(&child, SKILL, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(marker) => self.skill(&child, path, &marker, depth + 1)?,
                        Err(Errno::NOENT) => self.categories(&child, &path, depth + 1)?,
                        Err(_) => return Err(Failure::UnsafeSource),
                    }
                    let current = fs::statat(directory, raw.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
                        .map_err(|_| Failure::UnsafeSource)?;
                    if identity(&info) != identity(&current) {
                        return Err(Failure::UnsafeSource);
                    }
                }
                FileType::RegularFile if !name.to_ascii_lowercase().ends_with(".md") => (),
                _ => self.remember(self.candidate(path, Status::UnsupportedEntry))?,
            }
        }
        if !same_stamp(
            &before,
            &fs::fstat(directory).map_err(|_| Failure::UnsafeSource)?,
        ) {
            return Err(Failure::UnsafeSource);
        }
        Ok(())
    }

    fn skill(
        &mut self,
        directory: &impl AsFd,
        path: String,
        marker: &Stat,
        depth: usize,
    ) -> Result<()> {
        let mut candidate = self.candidate(path, Status::InvalidSkill);
        let Ok(document) = read_file(directory, SKILL, marker) else {
            return self.remember(candidate);
        };
        let marker_report = validation::validate(std::iter::once((SKILL, &document)), None);
        candidate.item.name = marker_report.name.filter(|name| valid_name(name));
        if self.secret.is_match(candidate.path.as_bytes())
            || self.secret.is_match(&document.content)
        {
            candidate.item.name = None;
            candidate.item.relative_path = None;
            return self.remember(candidate);
        }
        if candidate.item.name.is_none() {
            return self.remember(candidate);
        }
        let mut captured = Package {
            valid: true,
            bytes: document.content.len(),
            tree: Tree::from([(SKILL.to_owned(), document)]),
            probes: vec![(SKILL.to_owned(), *marker)],
            sensitive: false,
        };
        self.resources(directory, "", depth, &mut captured)?;
        if captured.sensitive
            || candidate
                .item
                .name
                .as_ref()
                .is_some_and(|name| self.secret.is_match(name.as_bytes()))
        {
            candidate.item.name = None;
            candidate.item.relative_path = None;
        } else if captured.valid
            && fs::statat(directory, SKILL, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|after| same_stamp(marker, &after))
            && validation::validate(
                captured
                    .tree
                    .iter()
                    .map(|(name, file)| (name.as_str(), file)),
                None,
            )
            .ok
        {
            self.accepted_bytes += captured.bytes;
            if self.accepted_bytes > MAX_ACCEPTED_BYTES {
                return Err(Failure::InventoryLimit);
            }
            candidate.item.digest = Some(package::tree_digest(&captured.tree));
            candidate.item.file_count = Some(captured.tree.len());
            candidate.item.total_bytes = Some(captured.bytes);
            candidate.item.observation.status = Status::Eligible;
            if self.keep.contains(candidate.item.candidate_id.as_str()) {
                candidate.tree = Some(captured.tree);
                candidate.probes = captured.probes;
            }
        }
        self.remember(candidate)
    }

    fn resources(
        &mut self,
        directory: &impl AsFd,
        prefix: &str,
        depth: usize,
        captured: &mut Package,
    ) -> Result<()> {
        let Ok(before) = fs::fstat(directory) else {
            captured.valid = false;
            return Ok(());
        };
        let Some(entries) = self.child_names(directory, depth)? else {
            captured.valid = false;
            return Ok(());
        };
        for raw in entries {
            let name = raw.to_str().map_err(|_| Failure::UnsafeSource)?;
            if prefix.is_empty() && name == SKILL {
                continue;
            }
            let path = child_path(prefix, name);
            if self.secret.is_match(path.as_bytes()) {
                captured.sensitive = true;
            }
            let Ok(stat) = fs::statat(directory, raw.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) else {
                captured.valid = false;
                break;
            };
            if package::path_check(&path).is_err() {
                captured.valid = false;
                break;
            }
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory if name == "__pycache__" => (),
                FileType::Directory => {
                    if let Ok(child) = open_child(directory, raw.as_c_str(), &stat) {
                        self.resources(&child, &path, depth + 1, captured)?;
                        if !fs::statat(directory, raw.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
                            .is_ok_and(|after| same_stamp(&stat, &after))
                        {
                            captured.valid = false;
                        }
                    } else {
                        captured.valid = false;
                    }
                }
                FileType::RegularFile => {
                    if stat.st_nlink != 1 {
                        captured.valid = false;
                        break;
                    }
                    if name.ends_with(".pyc") {
                        continue;
                    }
                    if captured.tree.len() == MAX_FILES
                        || stat.st_size < 0
                        || stat.st_size as usize > MAX_FILE_BYTES
                        || captured.bytes + stat.st_size as usize > MAX_TOTAL_BYTES
                    {
                        captured.valid = false;
                        break;
                    }
                    if let Ok(file) = read_file(directory, name, &stat) {
                        if self.secret.is_match(&file.content) {
                            captured.sensitive = true;
                        }
                        captured.bytes += file.content.len();
                        captured.probes.push((path.clone(), stat));
                        captured.tree.insert(path, file);
                    } else {
                        captured.valid = false;
                    }
                }
                _ => captured.valid = false,
            }
            if !captured.valid {
                break;
            }
        }
        if !fs::fstat(directory).is_ok_and(|after| same_stamp(&before, &after)) {
            captured.valid = false;
        }
        captured.probes.push((prefix.to_owned(), before));
        Ok(())
    }
}

struct Package {
    valid: bool,
    bytes: usize,
    tree: Tree,
    probes: Vec<(String, Stat)>,
    sensitive: bool,
}

fn read_file(parent: &impl AsFd, name: &str, before: &Stat) -> rustix::io::Result<File> {
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || before.st_nlink != 1
        || before.st_size < 0
        || before.st_size as usize > MAX_FILE_BYTES
    {
        return Err(Errno::INVAL);
    }
    let fd = fs::openat(parent, name, REGULAR_FILE, Mode::empty())?;
    if !same_stamp(before, &fs::fstat(&fd)?) {
        return Err(Errno::STALE);
    }
    let input = std::fs::File::from(fd);
    let mut content = Vec::new();
    (&input)
        .take((before.st_size as u64) + 1)
        .read_to_end(&mut content)
        .map_err(|_| Errno::IO)?;
    if content.len() != before.st_size as usize
        || !same_stamp(before, &fs::fstat(&input)?)
        || !same_stamp(
            before,
            &fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?,
        )
    {
        return Err(Errno::STALE);
    }
    Ok(File {
        content,
        executable: before.st_mode & 0o111 != 0,
    })
}
