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

## Qualification

```bash
cargo test --locked --manifest-path rust/Cargo.toml
python3 -B rust/tests/parity.py
```

CI runs the Python comparison suite and qualifies the optimized native
archives on Linux and macOS. Real MCP clients verify both transports against a
fresh native registry. Python is a separate test oracle; the native executable
does not invoke it. Migration from an existing Python installation is out of scope.

To assemble a local, unshipped Linux or macOS test archive from an already built
executable, pass its absolute path and an existing private output directory to
`rust/scripts/package-candidate.sh`. It does not install or publish files. The
archive includes optional Hermes and OpenClaw adapters alongside the native
CLI. On Linux, `rust/scripts/package-candidate-deb.sh` also builds an opt-in
Debian candidate under a separate path. CI checks the extracted package and
builds a local candidate container.

The existing Chromium management suite also runs against the native service.
To check the optional adapters on a trusted Hermes checkout, run
`python3 rust/tests/qualify_hermes.py --help`. It uses a disposable profile,
does not contact a model, and requires Hermes without Python Skillstore.
Use `--include-automatic` with a Hermes release that supports plugin idle tasks.
The check exercises real skill changes and supporting files, restart after an
unacknowledged backup, destination recovery, and discovery from a staged restore.

For automatic private archives, configure the Hermes `skillstore-backup`
plugin with `auto_backup: true`, the native executable, and an owner-private
`backup_dir` outside the profile. The same operation is available on demand:

```bash
skillstore-rust backup-hermes --profile-root /path/to/hermes-profile \
  --if-changed-to /path/to/private-backups
```

The command retains verified `hermes-auto-<SHA256>.tar.gz` snapshots and
reports `created: false` when it reuses an archive. A snapshot
includes paths, ordinary permission modes, and exact file contents. Active
timestamps and hidden entries immediately under `skills/` are excluded.
Both implementations first look for an exact compressed match, then check
retained automatic archives for the same snapshot across tar and gzip
encodings. The receipt always gives the SHA-256 of the retained archive's
compressed bytes. Either implementation can use it to verify and stage a
restore.

The comparison starts with the most recently written archives and may read
each retained archive when the snapshot changes or reverts. It stops after
15 seconds from backup start to leave time for publication within the
Hermes hook's 30-second timeout. If comparison runs out of time or space for
temporary expansion, the command saves the newly staged archive. This can add
a second encoding of an older snapshot. Exact compressed matches still verify
without scanning the history.

The `skillstore-sync` adapters can save explicitly allowed skill directories to
an agent's private tracked registry. An explicitly configured review version
submits its exact saved revision as a pending review. Configure the adapter's
`reconcile_command` as `["/absolute/path/to/soulsteads-skillstore", "auto-sync"]`
to use the native reconciler. The archive includes the Hermes adapter under
`plugins/skillstore-sync` and the OpenClaw adapter under
`integrations/openclaw/skillstore-sync`. This command reads the adapter's
request from stdin and uses the profile's owner-private `skillstore-sync`
directory. The portable reconciler and `auto-sync` use the same journal in
that directory, including recorded revisions and pending review receipts.
The journal retains up to eight candidate saves at a revision when delivery is
uncertain and reconciles the exact accepted digest with the registry. Both
helpers recover using the review policy recorded with that digest.

To enroll newly authored skills, opt in to a selected directory under
`skills/`. The first scan records its existing names. A configured
`review_prefix` requests a distinct pending version per captured revision.
See the [automatic skill sync guide](../docs/automatic-skill-sync.md) for
directory preparation, review policy, and journal compatibility.

Run `python3 -B rust/tests/qualify_auto_sync.py --skillstore /absolute/path/to/soulsteads-skillstore`
to verify both reconcilers against a fresh native registry. The check covers
Hermes profile and OpenClaw profile/workspace scope, readback of supporting
files, delayed delivery between helper versions, and authored discovery with
per-revision review receipts.

## Intentional differences in the candidate

- Off-loopback HTTP listeners require `--private-read`. To share a registry, use
  client tokens and protect transport with TLS; the MCP HTTP listener stays on
  loopback.
- The native registry client does not use environment proxy settings or forward
  requests through redirects. Use the registry URL directly. For a private CA,
  set `SSL_CERT_FILE` to the absolute path of its PEM trust bundle. With this
  setting, the client trusts the selected bundle and still verifies the server
  name. The native client does not load an OpenSSL `SSL_CERT_DIR` store.
- Registry paths are validated before opening entries, and entry symlinks are not
  followed. Unknown or pending registry journals are not interpreted by the
  read-only registry layer.
- MCP Skills projection has a known integer compatibility limit. It emits
  integers exactly from `-9223372036854775808` to `18446744073709551615`. Python
  currently projects larger integers too. Rust does not round or stringify
  those numbers: a reviewed skill containing one is omitted from
  `skills/list`, and its Skills lookup is rejected. Quoted numeric strings
  remain strings. Quote large numeric identifiers if they are meant to be
  strings. Otherwise eligible reviewed packages with these integers remain
  discoverable through `resources/list`. `resources/read` returns the original
  instruction and supporting files. Registry admission uses its own validation.
- MCP resource media types use a fixed table covering common text and media
  files, including captions, patches, HEIC and HEIF images, Ogg and AAC
  media, and common archive formats. Python's platform MIME database may
  assign different types to other extensions. Unrecognized extensions are
  served as bytes. A recognized compression suffix can retain the underlying
  media type, with the original compressed bytes left intact.
- The Rust candidate's help text is not a byte-for-byte copy of Python's. Error
  codes and JSON details remain the contract for scripts.

This is a side-by-side candidate. Qualification covers features and behavior on
fresh installs, not migration from an existing Python installation.

### Installing the GitHub preview

The `rust-v0.2.0-beta.1` prerelease provides native archives for Linux AMD64
and ARM64 and macOS ARM64 and Intel, plus Linux Debian packages.
Both Linux architectures require glibc 2.39 or later. Use
`scripts/install-release.sh rust /absolute/path/to/new-prefix` for a
checksum-verified install. Its only public command is
`soulsteads-skillstore-rust`. Use a separate explicit `--store` for preview
testing. Normal Python installation remains on the stable release. The
release's Homebrew formula is named `soulsteads-agent-skillstore-rust`.
