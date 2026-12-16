# Skillstore Rust port

Python is the supported implementation and remains unchanged. This directory
contains a side-by-side Rust port. Nothing in this crate installs or launches a
second Skillstore service.

## Parity coverage

This first slice covers in-memory package interchange, file manifests and tree
digests, strict sorting of new release versions, and integer-only audit event
hashes (not journal I/O). Tree identity is based on
sorted paths, modes and hashes, not the gzip compressor's bytes. The parity
driver is internal and does not replace the Skillstore CLI.

| Area | Required before switching |
| --- | --- |
| Package and versions | Metadata, validation and diff reports, filesystem I/O, legacy reads, and documented errors |
| Registry | Compatible existing files and locks, review rules, proposals, audit hashes, import/export, and interrupted-operation recovery |
| Installed skills | Receipts, session holds and locks, preview, install/update, rollback and recovery |
| Private skills | Tracking and Hermes backups, scoped private SQLite revision history, and release-ticket reconciliation |
| Interfaces | CLI options, JSON, exit codes, HTTP, MCP stdio and Streamable HTTP, real browser workflows, and native integrations |
| Operations | Standalone install/service and supported platforms, shipped bundles, and tested rollback to Python |

Do not run both writers against important state until mixed-version writes
and recovery are tested. Use disposable copies for cross-implementation tests.
Before removing Python, prove that the complete workflows work on supported
platforms and verify a clean rollback using data the Rust build wrote.

## Run the current checks

From this directory, with Rust and Cargo installed:

```bash
cargo test --locked
cargo build --locked --bin parity-driver
python3 tests/parity.py
```

The final command needs the Python implementation's existing PyYAML
dependency. Python is the test oracle; the Rust executable does not invoke it.
