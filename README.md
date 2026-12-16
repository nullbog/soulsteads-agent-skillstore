# Soulsteads Agent Skillstore

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-skillstore/actions/workflows/source-qualification.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-skillstore/actions/workflows/source-qualification.yml)

[Documentation](docs/usage.md)

**Find, review, and reuse agent skills from a versioned local catalog.** Skillstore makes shared skills easier to discover while keeping storage and publishing under your control.

**Scope:** Skillstore is for reviewing and distributing versioned skills; [Home](https://github.com/soulsteads/soulsteads-agent-home) keeps local skill files in place. Use Skillstore when you need a reviewed version others can discover; start with the [usage guide](docs/usage.md) to publish or install one.

[Usage guide](docs/usage.md) · [Architecture](docs/ARCHITECTURE.md) · [Support](docs/support.md)

## What you can do

- Submit a skill for review and approve an exact package version.
- Find an approved release, preview what it will install, and install it into your agent’s workspace.
- Use [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) to maintain the files and settings of an individual agent; use Skillstore to review and distribute shared skill versions.

## Try it

Start with the read-only help to see available commands and safe next steps:

```sh
python -m skillstore --help
```

## Guides

[Usage guide](docs/usage.md) · [Architecture](docs/ARCHITECTURE.md) · [Support](docs/support.md)


**A registry and installer for reviewed, versioned Agent Skills.** Share a
skill across projects or harnesses, see exactly what was approved, and choose
when to update. Run it locally or serve a shared registry. Neither Agent Home
nor a model account is required.

**Early release:** [v0.2.0](https://github.com/soulsteads/soulsteads-agent-skillstore/releases/tag/v0.2.0)
provides a Python wheel and source distribution. Follow the
[tagged quickstart](https://github.com/soulsteads/soulsteads-agent-skillstore/blob/v0.2.0/README.md#quickstart)
for that version. Skillstore is tested on Linux; macOS qualification is pending
and Windows is not supported.

## Start here

- **Install a reviewed skill:** Follow the [local quickstart](#quickstart) to
  review, install, and recover a sample without changing your harness setup.
- **Share a registry:** Read the [shared registry guide](docs/usage.md#shared-registries)
  for access and reviewer setup. The [browser dashboard](docs/usage.md#browse-the-registry-in-a-browser)
  is available on `main` and is not included in v0.2.0.
- **Back up skills privately:** Use [tracking-only mode](docs/usage.md#tracking-only-mode)
  without setting up a registry or review workflow.

[Architecture](docs/ARCHITECTURE.md) · [Operator guide](docs/usage.md) · [Tested harnesses](docs/support.md#native-discovery)

## What it does

- **Review before adoption.** Submit a package with its source revision and
  approve a specific version. Check its review, digest, and proposed file
  changes before installing it. Contributors can propose improvements for review.
- **Update on your terms.** Install the exact version you choose. Skillstore
  refuses to overwrite local edits or directories it doesn't manage.
- **Recover offline.** Roll back an update or restore a removed skill using
  snapshots stored beside the active skills directory. Receipts record what
  was installed and where it came from.

## Install from source

Prefer Docker or Podman? See the [container deployment guide](docs/containers.md).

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

### Start a private Linux user service

On Linux with a running systemd user manager and a free port 8765, run:

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash -s -- --service)
```

This installs the checksum-verified release in your user data directory, creates
an empty private registry and a non-reviewer agent token file, and starts the
loopback user service. It prints `http://127.0.0.1:8765/v1/health` and the path
to the private token file without printing its contents. This release serves a
JSON API, not a browser workspace. Use `--prepare-service` instead if you want
the unit installed without starting it. An existing service or install directory
is not overwritten. Stop it with
`systemctl --user disable --now soulsteads-agent-skillstore.service`.

### Try a disposable registry without systemd

Run this in Bash; no checkout is needed:

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash)
```

The script verifies the
product's pinned release wheel, installs it with PyYAML into a private temporary
virtual environment, and initializes a local registry. It submits, approves,
and finds one example skill version. Python 3.11+, `curl`, `uv`, and network
access to GitHub and the Python package index are required. If you already have
`soulsteads-skillstore`, run `bash install.sh --installed` to skip the
installation. The script reports the registry path and elapsed time, and does
not install a skill into any active skill root. Remove the printed demo
directory when you no longer need it.

### Walk through the workflow manually

Publish and install a sample skill, then recover it without the registry.
Run both blocks in the same shell. They work in a disposable directory and
leave your harness configuration untouched. The `--actor` names in this local
example are labels, not authentication. For separate permissions, see
[shared registries](docs/usage.md#shared-registries).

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

- [Choose a native target](docs/usage.md#native-targets) for Codex, Claude Code,
  Hermes, OpenClaw, OpenCode, or Pi. Use explicit `--target` for a standalone
  Soulsteads Harness or another operator-configured skill root.
- [Configure the stdio MCP server](docs/usage.md#mcp) in a compatible harness.
- [Connect over Streamable HTTP](docs/usage.md#connect-directly-over-streamable-http) for authenticated, read-only catalog access.
  Skillstore does not edit native configuration or grant execution permissions.
- [Connect Hermes to a shared registry](docs/usage.md#hermes-with-a-remote-registry-and-local-backups)
  over stdio MCP and enable private skills-only backups on the agent host.
- [Use the native Hermes Skillstore plugin](docs/usage.md#native-hermes-skillstore-plugin)
  to find, preview, and install reviewed skills without MCP.
- [Submit skill updates through MCP](docs/usage.md#contribute-a-skill-through-mcp)
  from an explicitly configured staging directory. Approval stays separate.
- [Track skills from Git](docs/usage.md#track-skills-from-git) using an offline
  checkout or a hosted HTTPS repository. Submit exact committed versions for review.
- [Install the native Hermes backup plugin](docs/usage.md#native-hermes-backup-plugin)
  to back up a profile's skills and restore them into a separate directory.
- [Import into a tracked Soulsteads Agent Home](docs/usage.md#tracked-agent-homes)
  through Home's native import. Skillstore does not manage the tracked lifecycle.

See the [operator guide](docs/usage.md) for updates, proposals, local edits,
backups, and migration, and [support and release checks](docs/support.md) for
the exact versions tested and the limits of those checks.

## License

Skillstore and its bundled `manage-skills` skill are licensed under the
[Apache License 2.0](LICENSE). Skills distributed through the registry retain
their own licenses.
