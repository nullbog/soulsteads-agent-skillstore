//! Building blocks for the Rust port. This crate does not replace the Python CLI.
#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
pub mod access_tokens;
pub mod audit;
#[cfg(target_os = "linux")]
pub mod audit_log;
pub mod catalog;
pub mod diff;
mod frontmatter;
pub mod http_transport;
#[cfg(target_os = "linux")]
pub mod init;
#[cfg(target_os = "linux")]
pub mod install_layout;
#[cfg(target_os = "linux")]
pub mod managed_install;
#[cfg(target_os = "linux")]
pub mod mcp_local;
pub mod mcp_stdio;
#[cfg(target_os = "linux")]
pub mod metadata_journal;
#[cfg(target_os = "linux")]
pub mod native_service;
pub mod package;
#[cfg(target_os = "linux")]
pub mod package_stage;
pub mod package_tree;
pub mod proposal_policy;
#[cfg(target_os = "linux")]
pub mod proposal_store;
pub mod recorded_version;
pub mod registry;
pub mod review_policy;
pub mod rpc_dispatch;
#[cfg(target_os = "linux")]
pub mod submission;
pub mod submit_intent;
pub mod targets;
#[cfg(target_os = "linux")]
pub mod tracked_schema;
pub mod validation;
pub mod version;
