//! Internal test driver; not a replacement for the public Skillstore CLI.
use serde_json::{json, Value};
use skillstore_port::{audit, package, version::Version};
use std::{
    env,
    error::Error,
    fs::File,
    io::{Read, Write},
    path::Path,
};

const MAX_ARCHIVE_BYTES: u64 = 24 * 1024 * 1024;

fn read_archive(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut archive = Vec::new();
    File::open(path)?
        .take(MAX_ARCHIVE_BYTES + 1)
        .read_to_end(&mut archive)?;
    if archive.len() as u64 > MAX_ARCHIVE_BYTES {
        return Err("archive exceeds parity fixture size limit".into());
    }
    Ok(archive)
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, path, actor, actor_kind, reviewers @ ..] if cmd == "init-fixture" => {
            println!(
                "{}",
                skillstore_port::init::init(path, reviewers, actor, actor_kind)?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, input, parent, stage] if cmd == "stage-package-fixture" => {
            use rustix::fs::{self, Mode, OFlags};
            let data = package::unpack(&read_archive(Path::new(input))?)?;
            let parent = fs::open(
                Path::new(parent),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            skillstore_port::package_stage::stage_package(&parent, stage, &data)?;
        }
        [cmd, tree] if cmd == "inspect-tree" => {
            let tree = skillstore_port::package_tree::read_tree(tree)?;
            println!(
                "{}",
                json!({"manifest": package::manifest(&tree), "tree_digest": package::tree_digest(&tree)})
            );
        }
        [cmd, path, name, from, to] if cmd == "diff-releases" => {
            let registry = skillstore_port::registry::Registry::open(path)?;
            let report = registry.diff(name, from, to)?;
            let mut value = serde_json::to_value(report)?;
            value["name"] = json!(name);
            value["from"] = json!(from);
            value["to"] = json!(to);
            println!("{value}");
        }
        [cmd, from, to] if cmd == "diff-archives" => {
            let old = package::unpack(&read_archive(Path::new(from))?)?;
            let new = package::unpack(&read_archive(Path::new(to))?)?;
            let report = skillstore_port::diff::diff_trees(&old, &new, "old", "new");
            println!("{}", serde_json::to_string(&report)?);
        }
        [cmd, path, name, version] if cmd == "read-package" => {
            let registry = skillstore_port::registry::Registry::open(path)?;
            std::io::stdout()
                .lock()
                .write_all(&registry.package(name, version)?)?;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, registry, input, version, actor] if cmd == "prepare-submit-fixture" => {
            let archive = read_archive(Path::new(input))?;
            println!(
                "{}",
                skillstore_port::submission::prepare(registry, &archive, version, actor)?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, registry] if cmd == "recover-submit-fixture" => {
            println!("{}", json!(skillstore_port::submission::recover(registry)?));
        }
        [cmd, name, version, event_id, dev, ino, metadata] if cmd == "make-submit-intent" => {
            use skillstore_port::submit_intent::SubmissionIntent;
            let metadata = read_archive(Path::new(metadata))?;
            let intent = SubmissionIntent::new(
                name,
                version,
                event_id,
                [dev.parse()?, ino.parse()?],
                &metadata,
            )?;
            std::io::stdout().lock().write_all(&intent.encode()?)?;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, registry] if cmd == "recover-proposal-fixture" => {
            println!(
                "{}",
                json!(skillstore_port::proposal_store::recover(Path::new(
                    registry
                ))?)
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, journal] if cmd == "inspect-metadata-journal" => {
            let mut raw = Vec::new();
            use skillstore_port::metadata_journal::{MetadataJournal, MAX_METADATA_JOURNAL};
            File::open(journal)?
                .take((MAX_METADATA_JOURNAL + 1) as u64)
                .read_to_end(&mut raw)?;
            let transaction = MetadataJournal::decode(&raw)?;
            std::io::stdout().lock().write_all(&transaction.encode()?)?;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, target, registry, name, version @ ..]
            if cmd == "managed-install-fixture" && version.len() <= 1 =>
        {
            let chosen = version.first().map(String::as_str);
            println!(
                "{}",
                skillstore_port::managed_install::install(target, registry, name, chosen)?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, target, name, version] if cmd == "managed-rollback-fixture" => {
            println!(
                "{}",
                skillstore_port::managed_install::rollback(target, name, version)?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, target, registry, name, version @ ..]
            if cmd == "managed-preview-fixture" && version.len() <= 1 =>
        {
            println!(
                "{}",
                skillstore_port::managed_install::preview(
                    target,
                    registry,
                    name,
                    version.first().map(String::as_str),
                    false
                )?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, target, name] if cmd == "managed-uninstall-fixture" => {
            println!(
                "{}",
                skillstore_port::managed_install::uninstall(target, name)?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, target] if cmd == "managed-status-fixture" => {
            println!(
                "{}",
                skillstore_port::managed_install::status(target, false)?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, target, label] if cmd == "managed-session-begin-fixture" => {
            println!(
                "{}",
                skillstore_port::managed_install::session_begin(target, label)?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, target, token] if cmd == "managed-session-end-fixture" => {
            println!(
                "{}",
                skillstore_port::managed_install::session_end(target, token)?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, target] if cmd == "managed-recover-fixture" => {
            println!(
                "{}",
                json!(skillstore_port::managed_install::recover(target)?)
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, registry, name, version, who, kind, decision, note]
            if cmd == "apply-decision-fixture" =>
        {
            println!(
                "{}",
                skillstore_port::submission::decide(
                    registry, name, version, who, kind, decision, note
                )?
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        [cmd, registry] if cmd == "recover-decision-fixture" => {
            println!(
                "{}",
                json!(skillstore_port::submission::recover_decision(registry)?)
            );
        }
        [cmd, journal, metadata] if cmd == "inspect-submit-intent" => {
            use skillstore_port::submit_intent::{SubmissionIntent, MAX_JOURNAL_BYTES};
            let mut raw = Vec::new();
            File::open(journal)?
                .take((MAX_JOURNAL_BYTES + 1) as u64)
                .read_to_end(&mut raw)?;
            let intent = SubmissionIntent::decode(&raw)?;
            let metadata = read_archive(Path::new(metadata))?;
            intent.verify_metadata(&metadata)?;
            std::io::stdout().lock().write_all(&intent.encode()?)?;
        }
        [cmd, path, query, unreviewed] if cmd == "list-skills" => {
            let registry = skillstore_port::registry::Registry::open(path)?;
            println!(
                "{}",
                json!(registry.list_skills(Some(query), unreviewed.parse()?)?)
            );
        }
        [cmd, path, name] if cmd == "latest-reviewed" => {
            let registry = skillstore_port::registry::Registry::open(path)?;
            println!("{}", registry.latest_reviewed(name)?);
        }
        [cmd, path, name, version] if cmd == "read-release" => {
            let registry = skillstore_port::registry::Registry::open(path)?;
            println!("{}", registry.release(name, version)?);
        }
        [cmd, input, expected @ ..] if cmd == "validate-package" && expected.len() <= 1 => {
            let archive = read_archive(Path::new(input))?;
            let report = skillstore_port::validation::validate_archive(
                &archive,
                expected.first().map(String::as_str),
            )?;
            println!("{}", serde_json::to_string(&report)?);
        }
        [cmd, input] if cmd == "inspect-package" => {
            let tree = package::unpack(&read_archive(Path::new(input))?)?;
            println!(
                "{}",
                json!({
                    "manifest": package::manifest(&tree),
                    "tree_digest": package::tree_digest(&tree),
                })
            );
        }
        [cmd, input, output] if cmd == "repack" => {
            let tree = package::unpack(&read_archive(Path::new(input))?)?;
            let mut handle = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(output)?;
            handle.write_all(&package::pack(&tree)?)?;
        }
        [cmd] if cmd == "audit-hash" => {
            let entry: Value = serde_json::from_reader(std::io::stdin().lock())?;
            println!("{}", audit::entry_hash(&entry)?);
        }
        [cmd] if cmd == "recorded-versions" => {
            use skillstore_port::recorded_version::RecordedVersion;
            let versions: Vec<String> = serde_json::from_reader(std::io::stdin().lock())?;
            let mut accepted = Vec::new();
            let mut rejected = Vec::new();
            for v in versions {
                match RecordedVersion::parse(&v) {
                    Ok(key) => accepted.push((key, v)),
                    Err(_) => rejected.push(v),
                }
            }
            accepted.sort_by(|a, b| a.0.cmp(&b.0));
            let accepted: Vec<Value> = accepted
                .into_iter()
                .map(|(key, version)| json!([version, key.is_prerelease()]))
                .collect();
            println!("{}", json!({"accepted": accepted, "rejected": rejected}));
        }
        [cmd] if cmd == "versions" => {
            let versions: Vec<String> = serde_json::from_reader(std::io::stdin().lock())?;
            let mut accepted = Vec::new();
            let mut rejected = Vec::new();
            for v in versions {
                match Version::parse(&v) {
                    Ok(key) => accepted.push((key, v)),
                    Err(_) => rejected.push(v),
                }
            }
            accepted.sort_by(|a, b| a.0.cmp(&b.0));
            let accepted: Vec<Value> = accepted
                .into_iter()
                .map(|(key, input)| json!([input, key.is_prerelease()]))
                .collect();
            println!("{}", json!({"accepted": accepted, "rejected": rejected}));
        }
        _ => return Err("internal parity-driver command is not supported".into()),
    }
    Ok(())
}
