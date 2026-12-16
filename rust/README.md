# Skillstore Rust port

Python is the supported implementation and remains unchanged. This directory
contains a side-by-side Rust port. Nothing in this crate installs or launches a
second Skillstore service.

## Parity coverage

The port currently covers in-memory package interchange, file manifests and tree
digests, strict sorting of new release versions, an isolated legacy ordering key, and integer-only audit event
hashes (not journal I/O). Rust can search the local catalog and read an exact or latest reviewed release
from a Python registry without modifying it. Rust reads regular skill
directories and exports archived packages only after checking their recorded
digest. Both versions are verified before comparing releases. The Rust diff
matches the tested Python unified hunks, file modes, binary and newline markers.
Validation checks the package files and YAML frontmatter against the Python
reports in the fixture suite. The Rust reader limits YAML resources; explicit
binary scalars, integers outside signed 128-bit range, some scalar key formats,
and exact YAML parser errors are not yet fully compatible. It does not
implement the separate MCP YAML projection. The tree reader supports UTF-8
paths with bounded traversal.

On Linux, Rust can also initialize a new registry that Python then verifies and uses for submission,
review, and installation. Tree identity is based on
sorted paths, modes and hashes, not the gzip compressor's bytes. The parity
driver is internal. The separate `skillstore-rust` binary lets you try the tested
local commands without replacing or installing the supported Python CLI.

| Area | Required before switching |
| --- | --- |
| Package and versions | Match remaining TAR compatibility and limits, remaining YAML and validation behavior, write-side filesystem I/O, legacy reads, and documented errors |
| Registry | Remaining legacy and error parity, general transaction recovery, proposals and import/export |
| Installed skills | Receipts, session holds and locks, preview, install/update, rollback and recovery |
| Private skills | Tracking and Hermes backups, scoped private SQLite revision history, and release-ticket reconciliation |
| Interfaces | CLI options, JSON, exit codes, HTTP, MCP stdio and Streamable HTTP, real browser workflows, and native integrations |
| Operations | Standalone install/service and supported platforms, shipped bundles, and tested rollback to Python |

The exact-version reader requires an existing registry lock and refuses pending
transactions. Fresh initialization is Linux-only and requires an unused path
under an existing user-owned parent. It refuses to replace or adopt existing
paths. A Linux-only staging helper can write private, unpublished package trees.
The experimental Linux admission path stages a pending package and writes its
Python-compatible journal without replacing a prior transaction. Rust and Python can replay the tested closed submit
intents, append the audit receipt once, and publish the pending release. Rust can also approve, reject, and withdraw with the local reviewer policy and
recover the tested single-release decision journals. General metadata recovery
(proposals and other multi-record operations) is not implemented. The Linux
managed installer supports preview, install/update, uninstall, registered
session holds, and offline rollback on external-state targets. Python and
Rust share receipts, backups and the tested interrupted-operation journals.
Legacy state migration and the public installer CLI remain outstanding. Do not use the internal qualification driver on production stores. Use disposable
copies for cross-implementation tests.
Before removing Python, prove that the complete workflows work on supported
platforms and verify a clean rollback using data the Rust build wrote.

## Try the local candidate

Use a disposable Linux directory. macOS now has a native parity lane, but
remains a release gate until the hosted run passes. The candidate is not a drop-in replacement:
the supported Python command names stay unchanged.

```bash
cargo run --locked --bin skillstore-rust -- --help
```

The Linux candidate supports local and remote catalog operations, registry
submission/review and proposal decisions, external-state managed installs and
offline rollback, and private Hermes/tracking backup and restore. Its loopback
service serves the existing web client, authenticates against Python-compatible
tokens, and supports scoped private-library read/save/submit/decision operations.
Native MCP covers the seven local stdio tools and authenticated Streamable HTTP,
including the optional read-only Skills projection.

This is not the full cutover: named legacy layout migration, uncommon parser
and diagnostic edge cases, packaging and active system services, and full
installed Linux/macOS and real Hermes-host qualification remain open. Native
stdio contribution and skills-only backup are opt-in, and planned service
definitions do not activate a service.

In addition to the Python differential suite, CI copies the native executable
into an isolated sandbox and runs the existing installed release qualifier
using the official Python MCP SDK as a test client. The standalone Rust
program itself does not use Python.

## Run the current checks

From this directory, with Rust and Cargo installed:

```bash
cargo test --locked
cargo build --locked --bins
python3 tests/parity.py
```

The final command needs the Python implementation's existing PyYAML
dependency. Python is the test oracle; the Rust executable does not invoke it.
