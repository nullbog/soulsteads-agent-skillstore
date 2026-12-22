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

[Try it locally](docs/quickstart.md) to install Skillstore and try a sample skill
without changing your agent’s setup. You’ll review a version, install it, and
restore it from a backup. No model or agent account needed.

To try the published release without a checkout, use the
[Bash quickstart](docs/quickstart.md#try-a-disposable-registry-with-bash).

Already installed? Start with [finding and installing a skill](docs/quickstart.md#quickstart).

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
