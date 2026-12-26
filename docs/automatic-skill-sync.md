# Automatically save skill changes

The Skillstore Sync plugin saves enrolled skills from Hermes or OpenClaw to the
agent's private Skillstore library. A save includes `SKILL.md` and the skill's
supporting files. A separate per-skill setting sends the next changed revision
to **Agent revision review** with the version you choose. A reviewer can inspect the
exact revision and decide whether to release it.

## Prepare the registry and profile

1. Create or choose an authenticated Skillstore registry. Use HTTPS for a
   registry outside loopback. Keep the registry's existing reviewer policy.
2. Mint a dedicated agent bearer for the profile. On the registry host, use the
   local registry directory, the agent ID you intend to enroll, and an unused
   token file in a private directory.

   ```sh
   soulsteads-skillstore --store /srv/skillstore --kind agent token my-agent \
     --token-file /path/to/private/my-agent.token
   ```

   Make the token file available to the client profile's operating-system user
   with mode `0600` or `0400`. Keep it outside the skills tree. Put only the
   absolute file path in plugin configuration. Use a distinct reviewer account
   for the pending queue.
3. Choose skill names to enroll. Set `expected_revision: 0` to start a private
   history for a new name, or obtain the exact current revision with
   `soulsteads-skillstore tracked history NAME` as that agent. A skill must have
   a valid `SKILL.md` whose name matches its enrolled name. A skill in a
   category can use a relative `path`, such as
   `documentation/my-skill`, beneath the selected `skills/` directory.

Use the plugin and helper from the same Skillstore distribution. The Python
wheel installs the Hermes plugin under
`skillstore/hermes_plugins/skillstore-sync` and the OpenClaw plugin under
`skillstore/openclaw_plugins/skillstore-sync`. In a source checkout, they are
under `plugins/skillstore-sync` and `integrations/openclaw/skillstore-sync`.

## Hermes

Install the whole `skillstore-sync` plugin directory under the selected profile's
`plugins/` directory. Add the plugin to that profile's existing
`plugins.enabled` list and configure its entry in `config.yaml`.

```yaml
plugins:
  enabled:
    - skillstore-sync
  entries:
    skillstore-sync:
      settings:
        auto_sync: true
        executable: /absolute/path/to/soulsteads-skillstore
        registry: https://skillstore.example.org
        owner: my-agent
        token_file: /path/to/private/my-agent.token
        skills:
          my-skill:
            expected_revision: 0
```

The plugin checks successful, settled Hermes skill edits and completed curator
runs. A new session and the native plugin idle task reconcile saved changes
after interruptions or external edits. Check the task with
`hermes plugins idle-tasks skillstore-sync` in the selected profile. A fresh
Hermes host reads updated plugin settings.

Hermes can run the bundled Python helper in its existing interpreter. To select
a native Skillstore build that includes the `auto-sync` command, add
`reconcile_command: [/absolute/path/to/soulsteads-skillstore, auto-sync]`
under `settings`.

## OpenClaw

Add the plugin directory to `plugins.load.paths` in the selected OpenClaw
profile. Include `skillstore-sync` in the profile's plugin allowlist and
enable its entry. Keep your other existing plugin entries. Select one configured
agent and scope in the plugin settings.

```json
{
  "plugins": {
    "allow": ["skillstore-sync"],
    "load": {
      "paths": ["/absolute/path/to/openclaw/skillstore-sync"]
    },
    "entries": {
      "skillstore-sync": {
        "enabled": true,
        "config": {
          "agent": "main",
          "scope": "workspace",
          "registry": "https://skillstore.example.org",
          "owner": "my-agent",
          "token_file": "/path/to/private/my-agent.token",
          "executable": "/absolute/path/to/soulsteads-skillstore",
          "reconcile_command": [
            "/absolute/path/to/python3",
            "/absolute/path/to/hermes_plugins/skillstore-sync/sync.py"
          ],
          "skills": {
            "my-skill": {"expected_revision": 0}
          }
        }
      }
    }
  }
}
```

Set `agents.defaults.workspace` or the named agent's `workspace` to an
absolute directory for workspace scope. Use `"scope": "profile"` to enroll
skills in the selected OpenClaw state directory instead. The hook observes
successful native file edits and applied Skill Workshop changes for the selected
agent. The Gateway groups nearby edit events and checks enrolled skills at
startup and during idle operation. An embedded `openclaw agent --local` turn
also reconciles native edits. Reload or restart the selected runtime after
changing plugin settings.

The example uses Python 3.11 or newer on Unix for the bundled portable helper.
When the deployed Skillstore binary includes `auto-sync`, set
`"reconcile_command": ["/absolute/path/to/soulsteads-skillstore", "auto-sync"]`
to use the native helper directly.

## Opt a version into review

Add `review_version` under a single enrolled skill. This example proposes
version `1.2.0` for the next changed private revision.

```yaml
skills:
  my-skill:
    expected_revision: 0
    review_version: "1.2.0"
```

Keep the original `expected_revision` in the profile configuration after
enrollment. The local journal follows subsequent saves from that starting
revision. A configured version is assigned to one revision. Pick a new version
when a later revision is ready for review. Removing `review_version` pauses
pending submission retries for that version and private saves continue. A
submission that already reached the registry stays in the review queue until a
reviewer decides it.

Automatic review requires a registry that supports guarded submissions.
For each owner and skill, the registry checks the version inside the same
transaction as it creates the ticket. An exact previously submitted revision
and version always resolves to its original ticket. A version already used
for a different revision yields `review-version-conflict`. The private save
still succeeds, and the conflicting review intent is closed. Choose an
unused version for your next edit, or submit the exact private revision
manually under an unused version.

In the dashboard, open **Agent skills → Show revisions** and use
**Submit for global review** on that revision. The result appears next to
the form. If the request result is uncertain, ask the reviewer to check
the owner, skill, revision and version. Retrying the exact revision and
version returns the same ticket if the registry already received it.

When a generated version collides with an earlier fixed-version intent in
the profile, the helper keeps that original intent and saves the new
revision privately. The next generated version can resume review without
changing the policy.

If the hook reports `review-guard-unsupported`, upgrade the registry and
helper together. The hook keeps outstanding review intents for exact retry.
Private saves can continue until the configured review policy reaches its
pending limit. The corresponding local skill edits remain available during
the pause. Remove the review policy if you need to continue saving privately
while the registry is awaiting upgrade.

Use `review_prefix` to request review for every future save of a skill.
It replaces `review_version` for that skill. For example,
`review_prefix: "1.4.0-review.team-a"` assigns revision 3 the version
`1.4.0-review.team-a.3`. Choose a different prefix for distinct release
owners. The registry's pending queue does not reserve a published version.
If an approval encounters a published-version collision, an authorized user
can submit the same private revision under an available version with
`soulsteads-skillstore tracked submit NAME REVISION VERSION`. The reviewer
can then reject the superseded ticket.

Changing or removing the prefix pauses unresolved submissions authorized by
the old prefix. Restore that exact setting to resume them. The hook retires
locally confirmed generated review intents after the registry returns the
ticket. If eight generated intents remain unresolved for one skill, resolve
them under their original settings or remove the prefix to continue saving
privately. The reviewer still decides whether to approve each proposal.

## Discover newly authored skills

Create a dedicated directory such as `skills/authored` under the selected
Hermes profile, OpenClaw workspace, or OpenClaw profile. The directory must
belong to the process user and must not be writable by group or other users.
Add the discovery setting alongside `skills`.

```yaml
discovery:
  directory: authored
```

In OpenClaw use `"discovery": {"directory": "authored"}` inside the plugin
`config`. You can omit named enrollments when selecting discovery alone.
Each newly authored immediate child needs a valid `SKILL.md` whose name
matches the directory. Named enrollments keep their existing policy. Use
`review_prefix` under `discovery` to apply the explicit version policy to
automatically enrolled children. With the example above, their saves are
private.

The initial baseline reserves the names already present. Initialize it after
you finish selecting the directory and before creating the first new skill.
Start the enabled Hermes session or OpenClaw Gateway, or use the local
preparation request below. The adapters also prepare the baseline before the
first relevant native tool edit. Preparation does not contact the registry.
Existing names can still be enrolled explicitly if you want to save them.

Discovery checks up to 128 directory entries. The profile can automatically
enroll new names while its combined named and automatically enrolled set fits
within 32. Previously enrolled names keep their slots when deleted or renamed.
Keep unmanaged copies of other people's skills outside the selected
directory. The hook can identify packages managed by Skillstore, Hermes Hub,
or ClawHub from their install records and markers.

Removing `discovery` pauses automatic enrollment and updates. Adding it back
for the same directory resumes the existing baseline and catches eligible
changes made during the pause. A moved or replaced directory stops discovery
until you restore the original directory at its configured path. To start a
separate directory enrollment, configure it in a separate profile with its
own credentials and state. Preserve the original profile's journal for
recovery. An older helper rejects the new discovery journal. Disable the
plugin before switching to an older helper, and retain the journal for when
you return to a compatible version.

The hook skips installed Skillstore packages, skills managed by Hermes Hub or
ClawHub. A deleted or renamed skill's earlier revisions stay in private
history. Hermes archive backups and restores remain separately configured in
the backup plugin.

If the registry is unavailable, local edits can still complete. The next
reconciliation checks the confirmed private revision before retrying an
interrupted save. If a different edit advanced the private library, compare the
local file and registry history before changing the enrollment. The hook
records progress in the profile's owner-only `skillstore-sync/state.json`.
Keep the journal when restarting or upgrading the helper. Disable the plugin if
you need to stop automatic saves and review submissions.

If you edit the skill again before the registry confirms delivery, the hook can
remember up to eight different bodies for that pending revision. It keeps each
body's original review version and confirms the selected body from the
registry's history. If the hook reports `save-candidates-limit`, allow the
registry to recover and reconcile again. If the registry still has the old
revision, restore one of the previously attempted local versions and reconcile
before saving additional changes. Keep the journal during this recovery. An
older sync helper will pause while the journal holds multiple candidates.

## Restore a private revision and resume sync

If sync is current and you only want to roll back your working files, stage a
verified older archive in the enrolled local directory. Keep the prior files
in a separate private location outside the skills tree. The next sync saves
the restored contents as a new private revision under the existing policy.
This path requires no separate registry restore.

To roll back in the dashboard, open **Agent skills → Show revisions** and
preview the selected revision before confirming the restore. The registry
appends the archived content if the displayed head is still current. The
dashboard then offers a download and the exact fields for resuming that
skill's local sync. The local skill, its siblings, and the review queue stay
as they were.

1. Pause edits to this skill. Use the original enabled profile and its own
   agent credential. Keep a copy of its current local skill and journal.
2. Stage the downloaded restored archive in a fresh private directory.
   Validate the extracted skill before swapping it into the existing
   enrolled path. With the agent token configured in the CLI's environment,
   the authenticated download command is
   `soulsteads-skillstore --store REGISTRY tracked get NAME REVISION ./restored.tar.gz`.
   The registry verifies the archive against its saved digest, and the
   resume operation independently checks every local skill file.
3. Add the dashboard's `resume` object to a private request file with the
   same profile, scope, root, state directory, registry, owner, executable,
   token-file path and named or discovery settings used by the adapter.
   Use the original enrollment revision in `skills`. Keep the request
   outside the skills directory and set mode `0600`.
4. Run the profile's configured helper command with the request on stdin.
   A native helper with resume support uses
   `soulsteads-skillstore auto-sync < ./resume-request.json`.
   The portable helper uses
   `python3 /path/to/skillstore-sync/sync.py < ./resume-request.json`.
   A `resumed` or `already-resumed` receipt permits normal editing again.

Resume accepts exactly one authenticated advance after the journal's last
synced revision and requires the same digest at the selected historical
source and new head. Equivalent bytes establish the match regardless of who
restored them. The helper checks the pinned current head, local validated
tree, and unresolved work before it updates only that skill's journal entry.
It writes no registry data and queues no review. Older helpers reject the
resume request. Upgrade the deployed helper before attempting it.

A verified restore clears pending saves for the same revision when every
pending digest differs from the restored digest. If the helper reports
`resume-unresolved-work`, resolve the pending work under the original policy
before retrying. On a head, journal, or source mismatch, compare the current
authenticated history and the last confirmed local revision. If the local
digest differs, stage the verified restored archive again. Keep the journal
intact for these checks.

## Helper interface

A lifecycle adapter calls the configured command with one UTF-8 JSON object
on standard input and reads one JSON receipt on standard output. The request
contains `schema: 1`, `profile`, `scope`, `root`, `state_dir`, `registry`,
`owner`, `token_file`, `executable`, and `skills`. Scope is
`hermes-profile`, `openclaw-profile`, or `openclaw-workspace`. The state
directory is `<profile>/skillstore-sync`, and skills are relative to the
selected root's `skills/` directory. Paths are absolute except a skill's
optional relative `path`. The token itself stays in the private credential
file until the helper authenticates against the selected registry.

To initialize or verify the discovery baseline locally, run the configured
reconciliation command with a request like this. Use the real selected
profile, workspace where applicable, registry, and paths from its settings.

```json
{
  "schema": 1,
  "prepare": true,
  "profile": "/path/to/profile",
  "scope": "hermes-profile",
  "root": "/path/to/profile",
  "state_dir": "/path/to/profile/skillstore-sync",
  "registry": "https://skillstore.example.org",
  "owner": "my-agent",
  "token_file": "/path/to/private/my-agent.token",
  "executable": "/absolute/path/to/soulsteads-skillstore",
  "skills": {},
  "discovery": {"directory": "authored"}
}
```

Save the request as an owner-only file and pass it on stdin to the helper.
For example, use
`soulsteads-skillstore auto-sync < /path/to/private/discovery-prepare.json`
with a compatible native helper. The preparation receipt reports a status
and, when ready, counts for preexisting and enrolled names.

A successful invocation returns `{"skills":{"NAME":{"status":"saved","revision":1}}}`.
A submitted receipt adds the ticket ID and registry review status. The helper
also returns per-skill statuses for skipped work, conflicts, and transient
errors. Concurrent reconciliation returns `{"status":"busy"}`. Invalid
configuration or unsafe local state exits nonzero with a fixed diagnostic.
