//! Building blocks for the Rust port. This crate does not replace the Python CLI.
#![forbid(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod contribution;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod recovery;
#[cfg(unix)]
pub mod service;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod access_tokens;
pub mod audit;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod audit_log;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod auto_sync;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod bootstrap_hermes;
pub mod catalog;
pub mod diff;
mod frontmatter;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod git_source;
pub mod hermes_backup;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod hermes_fs;
pub mod http_transport;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod init;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod init_cli;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod install_layout;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod managed_install;
pub mod mcp_http_rpc;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod mcp_http_transport;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod mcp_local;
pub mod mcp_skills;
pub mod mcp_stdio;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod metadata_journal;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod migrate_state;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod native_service;
pub mod package;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod package_stage;
pub mod package_tree;
pub mod proposal_policy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod proposal_store;
pub mod recorded_version;
pub mod registry;
pub mod remote_client;
pub mod review_policy;
pub mod rpc_dispatch;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod submission;
pub mod submit_intent;
pub mod targets;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod tracked_decision;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod tracked_publication;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod tracked_schema;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod tracked_write;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod tracking;
pub mod validation;
pub mod version;
