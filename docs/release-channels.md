# Skillstore GitHub release channels

Stable Skillstore is Python and ships as `v0.3.0`. Keep it marked as the latest
stable GitHub release. Its wheel and source distribution continue to support
Python 3.11 and later. The target-specific archive bundles wheels for
CPython 3.12. The Rust preview tag is `rust-v0.2.0-beta.1`. Create it as a
GitHub prerelease, then let stable continue to resolve as latest.

| Channel | Bash command | Homebrew formula | Debian package | Executable |
| --- | --- | --- | --- | --- |
| Stable | `scripts/install-release.sh stable /absolute/new-prefix` | `soulsteads-agent-skillstore` | `soulsteads-agent-skillstore` | `soulsteads-skillstore`, `skillstore` |
| Rust preview | `scripts/install-release.sh rust /absolute/new-prefix` | `soulsteads-agent-skillstore-rust` | `soulsteads-agent-skillstore-rust` | `soulsteads-skillstore-rust` |

Linux AMD64 and ARM64 Rust preview packages support glibc 2.39 and newer.
The Bash and Homebrew installers reject older or unavailable glibc before
installing the payload. This is a supported-host floor even on machines
where a particular command can run with an older loader.

Add each chosen prefix's `bin` to PATH. The preview does not own the stable
command names. Use a distinct explicit registry store for preview testing.
The root `install.sh` [installs the stable CLI](quickstart.md#install-skillstore)
in a versioned per-user directory. Use the channel installer for an explicit
new prefix or the Rust preview. Neither default path starts a service.
Pass `--demo` to the root installer to try a disposable registry instead.

In Bash on Intel macOS with existing Python.org 3.12 or older OpenSSL command
links, install the Brew dependencies without linking them globally before
installing the stable formula. This preserves existing command links.

```sh
dependencies=$(brew deps --include-build python@3.12)
while IFS= read -r dependency; do
  case "$dependency" in
    openssl|openssl@[0-9]*) brew install --skip-link "$dependency" </dev/null ;;
  esac
done <<< "$dependencies"
brew install --skip-link python@3.12
```

The stable formula selects Brew’s `python@3.12` through its private opt
path and installs PyYAML from the verified archive wheelhouse.

Each GitHub release distributes one `SHA256SUMS`, four platform archives,
and its own formula. Stable also distributes its Python wheel, source
distribution and architecture-independent Debian package. The preview
uploads architecture-specific Debian packages. The download filenames use a
dot before the beta suffix, for example
`soulsteads-agent-skillstore-rust_0.2.0.beta.1_amd64.deb`.
Debian still reports version `0.2.0~beta.1`, which sorts before `0.2.0`.
Formula files can be placed under `Formula/` in a Homebrew tap.

For release operators, create the exact tag and dedicated GitHub draft
with the prerelease flag appropriate to its channel. Dispatch **Skillstore
release channels** on that tag with its explicit channel and tag inputs.
The hosted jobs build and smoke-test on Intel and ARM Linux and macOS,
then verify the exact collection and run Homebrew installs. The hosted
Ubuntu ARM64 image does not include Homebrew. That job bootstraps it from
a digest-pinned official installer and may build dependencies from source. Use the
attach option to upload checked assets to that draft. Review the complete
asset inventory and published digests before publishing. No PyPI upload is
part of these workflows.
