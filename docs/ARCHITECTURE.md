# Architecture

**[Agent Skillstore](../README.md)**  /  [All guides](guide.md)

Agent Skillstore distributes ordinary Agent Skills as reviewed, versioned
packages while keeping installation and recovery local to a selected skills
directory. It is not an agent runtime: copying a skill does not execute it,
change harness configuration, or grant permissions. A registry is optional;
tracking-only snapshots provide private history without publication or review.

## Three separate authority paths

Skillstore deliberately keeps three paths apart:

1. **Registry release:** a contributor submits validated package bytes and an
   independently authorized reviewer approves that exact digest. Review makes a
   release eligible for adoption; it does not change any skills directory.
2. **Locally managed target:** an operator selects one exact reviewed version
   and asks one target to adopt it. The target's receipt, retained trees, lock,
   session registrations, and transaction record govern update and rollback.
3. **Tracking-only backup:** a tree owner archives a selected skills tree and
   restores it only into a new recovery directory. It has no registry, reviewer,
   publication, or live-target merge step.

The same words—"backup" and "recovery"—therefore describe different objects.
Managed rollback restores a retained, locally installed version; tracking and
Hermes backups stage files for inspection; registry recovery repairs metadata.
The operator procedures live in [usage](usage.md), while [support](support.md)
records tested runtime and release-gate scope.

## Main components

```mermaid
flowchart TD
  Package[Skill package] --> Validate[Verify files and compute digest]
  Validate --> Store[LocalStore: versions, reviews, and audit]
  Store --> Registry[Optional RPC registry server]
  Store --> Discover[CLI, stdio MCP, and native plugins]
  Registry --> Discover
  Discover --> Target[Installation\nskills directory + sibling private state]
  Target --> Receipt[Receipts, snapshots, and locks]
  Tracking[Private tracking snapshots] --> Recovery[Fresh recovery directory]
```

The durable registry format is a browsable directory. `store.json` records the
store identity and review policy; each skill version has a `release.json` and a
plain package tree; proposals stay separate from releases; `audit.jsonl` is a
hash-chained history. `LocalStore` writes metadata atomically and uses a
write-ahead transaction record so reopening the store can finish an interrupted
operation. A submitted version is *pending*, not authoritative. Only a
separately authorized reviewer can make it *reviewed*; rejected and withdrawn
records remain inspectable. Package validation and the recorded tree digest are
checked again when a reviewer approves content and when it is fetched.

An installation target is deliberately separate from the registry. The active
skill is copied to the selected skills root. Its private lifecycle state lives
beside that root (normally `.skillstore-<target name>`), not inside a harness
configuration file. That state contains receipts, retained prior trees,
registered sessions, a lock, and, when needed, a transaction record. Before a
replacement, Skillstore refuses unmanaged directories, local byte changes, or
active registered sessions. The registrations are cooperation locks, not process
discovery: an operator must stop a lost consumer before ending a stale
registration. Updates, uninstalls, and rollbacks use staged trees and retained
snapshots so an interrupted operation can be recovered instead of silently
overwritten. `status` reports provenance and local cleanliness; it may complete
a pending target transaction after checking the target state.

`targets.py` maps an explicit harness, scope, and existing root to a known
skills directory for Codex, Claude Code, Hermes, OpenClaw, OpenCode, Pi, and
an advisory Soulsteads Agent Home target. This adapter is a path plan, not
runtime discovery or configuration editing. The CLI and stdio MCP adapter use
the same store and target rules. The bundled Hermes Skillstore plugin exposes
catalog, preview, install, and status surfaces for the active profile; the
separate backup plugin handles skills-only backups. Their manifests declare
which tools are available, while `docs/usage.md` documents the required
profile configuration and opt-in agent installation/backup settings.

A store may be served over the repository's RPC interface. `RemoteStore` keeps
the same high-level client API, rejects credential-bearing URLs and redirects,
and requires HTTPS for authenticated non-loopback registries. The separate
Streamable HTTP MCP listener is narrower: it binds locally and exposes only
reviewed catalog search and inspection. It does not expose drafts, approvals,
installation targets, or private tracking snapshots. Installation still runs
locally through the CLI, stdio MCP, or native plugin.

## Example: reviewed release to a local install

```mermaid
sequenceDiagram
  participant Author
  participant Store as Registry store
  participant Reviewer
  participant Operator
  participant Target as Local skills target
  Author->>Store: submit validated package v1.2.0
  Store-->>Author: pending release with digest
  Reviewer->>Store: inspect/diff and approve exact digest
  Store-->>Reviewer: reviewed release and audit event
  Operator->>Target: preview v1.2.0
  Operator->>Target: install v1.2.0
  Target->>Target: verify bytes, stage tree, retain snapshot
  Target-->>Operator: receipt and clean status
```

The example has two intentional decision points. Review is independent of the
submitter and binds to the exact digest. Adoption is also explicit: the
operator previews an exact reviewed version, then installs it into one target.
There is no automatic update service. A later rollback restores a locally
retained version without contacting the registry, but still refuses local
changes or active registered sessions. A pending target transaction is recovered
at the target; a pending registry transaction is recovered when the store is
opened. Neither process turns a failed operation into proof that no bytes
changed.

For a submission, the registry stages the package and release record. A compact,
versioned journal identifies that directory and records the length and checksum of
the exact release record; it does not carry a second copy of the inventory. The
registry makes the matching audit entry durable before publishing the pending
release. This submission path requires a Linux filesystem with atomic
no-replace rename support. After an interruption, run
`soulsteads-skillstore --store <registry-path> verify` on the original registry
with a build that supports submission recovery, before copying or migrating it.
Recovery checks the staged directory's filesystem identity as well as its
contents. If the version is present afterward, it remains immutable. Older
builds may refuse to open or write to the registry while the journal is present.
Do not remove the journal or its staged files to bypass recovery. This does not
repair unaudited releases left behind by older builds without a journal.

Tracking-only mode follows a different path. It archives a selected skills tree
into an owner-private snapshot directory and restores only to a new recovery
directory after digest validation. Those archives can include unpublished local
edits and are never registry releases. Git support similarly records a selected
revision and compares it with the stored digest; it does not poll, push, or
publish automatically.

## Where to look

- [`src/skillstore/store.py`](../src/skillstore/store.py) — registry layout,
  review states, proposals, audit chain, and metadata recovery.
- [`src/skillstore/install.py`](../src/skillstore/install.py) — receipts,
  local-change/session checks, staging, rollback, and uninstall recovery.
- [`src/skillstore/package.py`](../src/skillstore/package.py) — package tree
  validation, manifesting, digests, and diffs.
- [`src/skillstore/targets.py`](../src/skillstore/targets.py) — explicit native
  target mappings.
- [`src/skillstore/tracking.py`](../src/skillstore/tracking.py) and
  [`src/skillstore/restore.py`](../src/skillstore/restore.py) — private
  snapshots and staged archive restoration.
- [`src/skillstore/remote.py`](../src/skillstore/remote.py),
  [`mcp.py`](../src/skillstore/mcp.py), and
  [`mcp_http.py`](../src/skillstore/mcp_http.py) — remote and MCP boundaries.
- [`docs/usage.md`](usage.md) and [`plugins/`](../plugins/) — operator wiring
  and the Hermes adapter manifests.
