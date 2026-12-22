# Soulsteads Agent Skillstore

![Agent Skillstore — Review skills before adoption.](assets/masthead.svg)

**[Quickstart](docs/quickstart.md) · [Usage](docs/usage.md) · [All guides](docs/guide.md)**

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-skillstore/actions/workflows/source-qualification.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-skillstore/actions/workflows/source-qualification.yml)

**Share agent skills your team can review before putting them to work.**

When someone updates a release checklist or review skill, see what changed and which version was approved before installing it. If it doesn’t work for your team, restore the previous setup from a backup. Skillstore works on its own.

## What is a skill?

A skill is a reusable set of instructions for an agent, sometimes with examples or supporting files. Think of a checklist for writing release notes or a guide for reviewing a pull request. Skillstore keeps the versions in one place so people can see what an agent will be asked to do before they install an update.

## Where it helps

- **Share a checklist the whole team can use.** Submit your release checklist once. A reviewer can read the submitted version, then approve it for the shared catalog. Teammates can preview what will change before installing it.
- **Keep improvements from taking effect by surprise.** After a release, someone proposes an extra step to catch missing upgrade notes. A reviewer sees exactly what changed and can publish that proposal as a new version. Teammates choose when to update.
- **Experiment without changing the team’s copy.** Save a rewrite of your code-review skill to a private library. Compare it with an earlier revision, restore that revision if you prefer it, or submit a specific version for review when it’s ready to share.

The [browser catalog](docs/usage.md#browse-the-registry-in-a-browser) is for browsing, comparing, and reviewing. Install into an agent’s setup with the [CLI or a connected harness](docs/quickstart.md#use-with-a-harness). Approval records a reviewer’s decision about that version; it doesn’t guarantee how an agent will behave.

## Skillstore in action

Browse reviewed skills and see which versions are ready to use. This desktop screenshot shows a demo registry. The browser catalog is included in the stable release.

![Skillstore’s desktop catalog showing three sample skills and their reviewed versions.](assets/skillstore-catalog.jpg)

## Quickstart

**Linux:** To install Skillstore and start its private user service, run this in a systemd login session. You’ll need Python 3.11+, `curl`, and `uv`.

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/scripts/install-service.sh | bash)
```

Open the URL it prints and sign in with the reviewer token from the private file. Your registry starts empty, ready for your skills. Already installed via Homebrew? [Reuse that CLI for the service](docs/quickstart.md#use-a-homebrew-installed-cli).

**CLI only (Linux or macOS):**

```bash
(set -o pipefail; curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh | bash)
```

This installs the CLI without a service, like [Homebrew](docs/release-channels.md). On macOS, initialize your registry before following the [LaunchAgent setup](docs/usage.md#macos-launchd).

[Check your installed version](docs/quickstart.md#install-the-stable-release). The Python `--version` option is available in newer source builds; the pinned v0.3.0 release predates it.

[Start your own private registry](docs/quickstart.md#start-your-own-registry) · [Add your first skill](docs/quickstart.md#quickstart)

## Guides

- [Set up a shared registry](docs/usage.md#shared-registries)
- [Browse skills in a browser](docs/usage.md#browse-the-registry-in-a-browser)
- [Back up skills privately](docs/usage.md#tracking-only-mode)
- [Connect a harness](docs/quickstart.md#use-with-a-harness)

[Architecture](docs/ARCHITECTURE.md) · [Support and release checks](docs/support.md)

## License

Skillstore and its bundled `manage-skills` skill are licensed under the
[Apache License 2.0](LICENSE). Skills distributed through the registry retain
their own licenses.

See [release channels](docs/release-channels.md) for native archives, Debian, Homebrew, and the opt-in Rust preview.
