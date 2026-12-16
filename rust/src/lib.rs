//! Building blocks for the Rust port. This crate does not replace the Python CLI.
#![forbid(unsafe_code)]

pub mod audit;
#[cfg(target_os = "linux")]
pub mod audit_log;
pub mod catalog;
pub mod diff;
mod frontmatter;
#[cfg(target_os = "linux")]
pub mod init;
#[cfg(target_os = "linux")]
pub mod install_layout;
#[cfg(target_os = "linux")]
pub mod managed_install;
#[cfg(target_os = "linux")]
pub mod metadata_journal;
pub mod package;
#[cfg(target_os = "linux")]
pub mod package_stage;
pub mod package_tree;
pub mod proposal_policy;
pub mod recorded_version;
pub mod registry;
pub mod review_policy;
#[cfg(target_os = "linux")]
pub mod submission;
pub mod submit_intent;
pub mod targets;
pub mod validation;
pub mod version;
