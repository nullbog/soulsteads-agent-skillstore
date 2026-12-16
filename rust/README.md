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
can serve the existing web client and the MCP stdio and Streamable HTTP
interfaces. Its service command renders or writes configuration without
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

CI runs the Python comparison suite and the installed-binary qualifier on
Linux and macOS. The qualifier uses the Python MCP SDK as a client; the Rust
executable does not invoke Python.

To assemble a local, unshipped Linux test archive from an already built
executable, pass its absolute path and an existing private output directory to
`rust/scripts/package-candidate.sh`. It does not install or publish files. The
optional Hermes adapters are unchanged; the archive does not include the Python
Skillstore core.

This is not a cutover. Uncommon YAML scalars and exact errors still need
comparison. Browser behavior, real Hermes-host integration, supported release
packages, service activation, and a rollback rehearsal using a disposable copy
of deployed state are separate qualification gates.
