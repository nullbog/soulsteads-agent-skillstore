# Skillstore quickstart

**[Agent Skillstore](../README.md)**  /  [All guides](guide.md)

[Back to Skillstore](../README.md)

Work through a local example using a disposable directory. No model account,
agent harness, or other Soulsteads tool is required.

## Install Skillstore

The [stable v0.3.0 release](https://github.com/soulsteads/soulsteads-agent-skillstore/releases/tag/v0.3.0) includes the browser catalog. Install the CLI as your normal user with Python 3.11+, `curl`, `uv`, and network access:

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash)
```

The installer verifies the release wheel and installs it under
`${XDG_DATA_HOME:-$HOME/.local/share}/soulsteads-agent-skillstore-cli/stable-v0.3.0`.
The CLI install and optional Linux service use separate directories, so you can
set up the service later without moving or removing the CLI.
Run the printed check command, then use the printed PATH command if you want
to call `soulsteads-skillstore` by name. The install doesn't create a registry,
add sample skills, or start a service. See [packages and Homebrew](release-channels.md)
for other installation options.
See [support and release checks](support.md) for platform and version details.

## Try a disposable registry with Bash

You can try the published release without a checkout or a running service.
Use Python 3.11 or newer, `curl`, `uv`, and network access to GitHub and the
Python package index.

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash -s -- --demo)
```

The script verifies the released v0.3.0 wheel's SHA-256, installs it and PyYAML
into a private virtual environment, and submits, approves, and finds one sample
skill version. It prints the temporary registry path and elapsed time. It
leaves active skill roots and global packages alone.

To see the sample in your browser, copy the two **Optional browser demo**
commands the installer printed. The first creates a private demo token file;
the second starts a private catalog in your terminal. Open
`http://127.0.0.1:8765/` on the same machine, enter the token from that file,
select **View skill** on **demo-skill** in **Global catalog**, then open
**Read skill instructions**. If port 8765 is busy, pick
another unused port in both the command and browser address. Stop the server
with Ctrl-C, then remove the printed demo directory when you're done.

If the canonical `soulsteads-skillstore` command is already on your PATH, use
`bash install.sh --installed` to run the same demo without a download. See the
[manual quickstart](#quickstart) to preview, install, and restore the skill.

### Prepare or start a private Linux user service

The same script can prepare a private local registry, a mode-0600 agent token
file, and a systemd user unit. Add `--prepare-service` to write those files
without contacting a service manager.

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash -s -- --prepare-service)
```

Use `--service` to prepare and start the service on Linux when a systemd user
manager is available and port 8765 is free. The service uses an authenticated
JSON API and browser catalog on `127.0.0.1`. The script prints the catalog
address, health URL, and private token file location. It
refuses to overwrite an existing unit or service data directory. Stop an
activated unit with `systemctl --user disable --now soulsteads-agent-skillstore.service`.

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

Publish and install a sample skill, then recover it without the registry.
Run both blocks in the same shell. They work in a disposable directory and
leave your harness configuration untouched. The `--actor` names in this local
example are labels, not authentication. For separate permissions, see
[shared registries](usage.md#shared-registries).

```sh
set -eu
work=$(mktemp -d)
work=$(cd "$work" && pwd -P)
cd "$work"
mkdir demo-skill
cat > demo-skill/SKILL.md <<'EOF'
---
name: demo-skill
description: Summarize a short note in one sentence.
---
Read the note and write one sentence that preserves its main point.
EOF

# Create a registry, submit the package, and approve the exact version.
soulsteads-skillstore init ./registry --reviewer demo-reviewer
soulsteads-skillstore --store ./registry --actor demo-author submit ./demo-skill 1.0.0 \
  --source https://example.org/demo-skills.git --revision quickstart-v1
soulsteads-skillstore --store ./registry --actor demo-reviewer review demo-skill 1.0.0 approve \
  --note 'Reviewed the demonstration instructions'

# Discover the release, preview the file changes, and install it.
soulsteads-skillstore --store ./registry search demo-skill
soulsteads-skillstore --store ./registry inspect demo-skill --version 1.0.0
soulsteads-skillstore --store ./registry preview demo-skill --version 1.0.0 --target ./skills
soulsteads-skillstore --store ./registry install demo-skill --version 1.0.0 --target ./skills
soulsteads-skillstore status --target ./skills
```

`status` now shows `demo-skill` at version `1.0.0` with a clean receipt. The
installed instructions are in `skills/demo-skill/SKILL.md`. Installation copies
files; it does not execute them. For a real package, record the actual source
URL and an immutable revision.

### Remove and restore offline

Remove the active copy, then restore it from the local snapshot. Neither command
needs access to the registry:

```sh
soulsteads-skillstore uninstall demo-skill --target ./skills
soulsteads-skillstore rollback demo-skill 1.0.0 --target ./skills
soulsteads-skillstore status --target ./skills
```

Keep the skill root and its sibling `.skillstore-skills` together for recovery.
Only the active copy is installed in the skill root.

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

