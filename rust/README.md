# Skillstore Rust candidate

Python remains the supported implementation. The native candidate is built
and tested alongside it and does not replace the existing command or service.

## Try it locally

From the repository root, build the candidate and use a disposable registry:

```bash
cargo build --locked --manifest-path rust/Cargo.toml --bins
rust/target/debug/skillstore-rust --help
```

The candidate supports local and remote catalog reads, Git and directory
submissions, reviews and proposals, managed installs and offline rollback,
private revision history and release tickets, and Hermes/tracking backups. It
can serve the existing web client. MCP stdio and Streamable HTTP both use
the official Rust SDK, with Skillstore handling its own permission checks. Its service command renders or writes configuration without
starting a user service.

The candidate can reopen the tested interrupted submission, review and proposal
journals, and explicitly move a legacy target's state out of the skill directory
without replacing the current state or changing its receipts. Unknown journals
are left in place for inspection.

## Qualification

```bash
cargo test --locked --manifest-path rust/Cargo.toml
python3 -B rust/tests/parity.py
```

CI runs the Python comparison suite and qualifies the optimized native
archives on Linux and macOS. Real MCP clients verify both transports. Python is used by
the test harness only; the native executable does not invoke it.

To assemble a local, unshipped Linux or macOS test archive from an already built
executable, pass its absolute path and an existing private output directory to
`rust/scripts/package-candidate.sh`. It does not install or publish files. The
optional Hermes adapters are unchanged; the archive does not include the Python
Skillstore core. On Linux, `rust/scripts/package-candidate-deb.sh` also builds
an opt-in Debian candidate under a separate path. CI checks the extracted
package and builds a local candidate container; neither is published.

The existing Chromium management suite also runs against the native service.
To check the optional adapters on a trusted Hermes checkout, run
`python3 rust/tests/qualify_hermes.py --help`. It uses a disposable profile,
does not contact a model, and requires Hermes without Python Skillstore.

## Intentional differences in the candidate

- Off-loopback HTTP listeners require `--private-read`. To share a registry, use
  client tokens and protect transport with TLS; the MCP HTTP listener stays on
  loopback.
- The native registry client does not use environment proxy settings or forward
  requests through redirects. Use the registry URL directly.
- Registry paths are validated before opening entries, and entry symlinks are not
  followed. Unknown or pending registry journals are not interpreted by the
  read-only registry layer.
- MCP Skills projection has a known integer compatibility limit. It emits
  integers exactly from `-9223372036854775808` to `18446744073709551615`. Python
  currently projects larger integers too. Rust does not round or stringify
  those numbers: a reviewed skill containing one is omitted from
  `skills/list`, and its Skills lookup is rejected. Quoted numeric strings
  remain strings. Quote large numeric identifiers if they are meant to be
  strings. This limit applies to the MCP projection, not registry admission.
- MCP resource media types use a built-in table rather than a machine's MIME
  database. Unrecognized extensions are returned as byte content.
- The Rust candidate's help text is not a byte-for-byte copy of Python's. Error
  codes and JSON details remain the contract for scripts.

This is not a cutover. Exact diagnostics and unsupported YAML edge cases,
release installation from supported packages, and rollback rehearsals on
representative existing data remain qualification gates.
