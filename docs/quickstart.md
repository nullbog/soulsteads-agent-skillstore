# Skillstore quickstart

**[Agent Skillstore](../README.md)**  /  [All guides](guide.md)

## Install the stable release

On Linux or macOS, run this as your own user. You'll need Python 3.11+, `curl`, `uv`, and network access to GitHub and the Python package index.

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash)
```

This installs the checksum-pinned stable v0.3.0 CLI in your private data
directory and links both command names into `~/.local/bin`. If that directory
isn't on your PATH, follow the printed instruction. No registry, tokens,
or background service are created by this command. For Homebrew and platform
packages, see the [release guide](release-channels.md).

For a newer Python build that includes this change, run
`soulsteads-skillstore --version` (or `skillstore --version`) to check the
installed package version offline. Neither a registry nor a token is required.
The published v0.3.0 wheel predates this option; the no-clone installers keep
using that verified wheel until the next stable release is published. For the
separate Rust preview, use `soulsteads-skillstore-rust --version`.

## Start your own registry

To set up the actual private browser catalog and API as a Linux user service,
run from a login session with systemd user services:

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/scripts/install-service.sh | bash)
```

If the Bash installer already installed the stable CLI (including in the previous
versioned location), this reuses it without downloading packages or creating
another environment. The installer prints the new registry's address
(`http://127.0.0.1:8765/`) and separate
mode-0600 agent and reviewer token files. Open the URL on the same computer,
enter the reviewer token, and choose **Connect**. Start adding your own
skills; the registry is empty. Existing registries and services are never
overwritten.

To prepare the registry and unit without starting systemd, run:

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash -s -- --prepare-service)
```

Use the printed command when ready. To run
without a service manager, or on macOS, follow the
[private registry guide](usage.md#shared-registries) and optional
[macOS service steps](usage.md#macos-launchd).

The Bash installation keeps state in
`${XDG_DATA_HOME:-$HOME/.local/share}/soulsteads-agent-skillstore`.
Stop a Linux user service with
`systemctl --user disable --now soulsteads-agent-skillstore.service`.
For remote access, first set up [private access](usage.md#connect-from-another-machine).

### Use a Homebrew-installed CLI

On Linux, use a trusted stable v0.3.0 Homebrew install instead of downloading
another copy of Skillstore:

```bash
launcher="$(brew --prefix soulsteads-agent-skillstore)/bin/soulsteads-skillstore"
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash -s -- --service --installed-cli "$launcher")
```

Only the setup script is fetched. It checks the selected stable installation,
creates the same private registry and tokens, and records that launcher's
real path in the unit. No `uv` or package reinstall is needed. Use
`--prepare-service` in place of `--service` to write the setup without
starting it. Review the service path after a Homebrew upgrade before
removing the prior keg.

### Try a disposable demo

Pass `--demo` to `install.sh` to install the stable CLI into a temporary
directory and run through a sample submission and review. Pass `--installed`
instead to run the demo with `soulsteads-skillstore` already on `PATH`. Both
leave the demo directory for inspection without starting a service or
installing a skill into your active skill root.

## Install from source

Prefer Docker or Podman? See the [container deployment guide](containers.md).

From a checkout of the revision you want to try, with Python 3.11 or later:

```sh
uv tool install .
```

Alternatively, run `python3 -m pip install .` in an activated virtual environment.
No model account or harness is needed for the quickstart.

The canonical command is `soulsteads-skillstore`. `skillstore` remains an
explicit compatibility alias for existing Hermes and MCP configurations; update
new scripts and service units to the canonical name.

### Debian package

For Debian 13 or later, build a binary package from a clean checkout with
`uv` and `dpkg-deb` available. This does not install the package or activate a
service:

```sh
scripts/build-deb.sh --out-dir ./dist/debian
```

The command builds the wheel from source, installs its payload under
`/usr/lib/python3/dist-packages` in `soulsteads-agent-skillstore`, generates
both `soulsteads-skillstore` and the `skillstore` compatibility alias, preserves
the bundled skills and Hermes plugins, and smoke-tests extracted bytes with an
isolated `HOME` and `PYTHONPATH`. The package depends on Python 3.11+ and
PyYAML; its isolated CLI smoke test also requires the system Python `yaml`
module (install Debian's `python3-yaml` when building locally). Git-backed skill
commands are a Debian `Recommends`.

The Debian version is derived from the built wheel's release version. It
preserves prerelease and epoch ordering; Python local version labels (such as
`+local`) are not supported for Debian builds. Epochs appear as `%3a` in artifact
filenames and `:` in package metadata.

## Quickstart

Add an existing skill from your own files. In the browser, connect with the
agent token from the private file and submit your skill's `.tar.gz` in
**Global catalog**. Fill in a version and where that exact revision came
from. This stages the skill for review; it does not install it anywhere.

Disconnect, then connect with the reviewer token. In **Catalog release review**,
open the pending release, read the instructions, and approve or reject
it. After approval it appears in **Global catalog**, where you can inspect
and download the reviewed version. Give collaborators their own tokens.
Use the [CLI](usage.md) or a [connected harness](#use-with-a-harness) to
preview and install an exact reviewed version in your chosen skill root.

## Use with a harness

- [Choose a native target](usage.md#native-targets) for Codex, Claude Code,
  Hermes, OpenClaw, OpenCode, or Pi. Use explicit `--target` for a standalone
  Soulsteads Harness or another operator-configured skill root.
- [Configure the stdio MCP server](usage.md#mcp) in a compatible harness.
- [Connect over Streamable HTTP](usage.md#connect-directly-over-streamable-http) for authenticated, read-only catalog access.
  Skillstore does not edit native configuration or grant execution permissions.
- [Connect Hermes to a shared registry](usage.md#hermes-with-a-remote-registry-and-local-backups)
  over stdio MCP and enable private skills-only backups on the agent host.
- [Use the native Hermes Skillstore plugin](usage.md#native-hermes-skillstore-plugin)
  to find, preview, and install reviewed skills without MCP.
- [Submit skill updates through MCP](usage.md#contribute-a-skill-through-mcp)
  from an explicitly configured staging directory. Approval stays separate.
- [Track skills from Git](usage.md#track-skills-from-git) using an offline
  checkout or a hosted HTTPS repository. Submit exact committed versions for review.
- [Install the native Hermes backup plugin](usage.md#native-hermes-backup-plugin)
  to back up a profile's skills and restore them into a separate directory.
- [Import into a tracked Soulsteads Agent Home](usage.md#tracked-agent-homes)
  through Home's native import. Skillstore does not manage the tracked lifecycle.

See the [operator guide](usage.md) for updates, proposals, local edits,
backups, and migration, and [support and release checks](support.md) for
the exact versions tested and the limits of those checks.

