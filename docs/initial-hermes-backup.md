# Initial private backup of a Hermes profile

Use `soulsteads-skillstore tracked bootstrap-hermes` from the approved
profile's machine. The command previews packages, saves selected skills as
private revision 1, and reads back an uncertain outcome. Both the Python
and native Skillstore clients use the same versioned command. The registry
uses its existing authenticated private library. The command requires the
installed client to support this operation.

Set up an existing private registry with its own-store identity. Use its
exact `store_id` from the owner-verified registry information. Give each
profile a dedicated Skillstore agent bearer for its owner. Mint it only
under the registry owner's existing token administration:

```sh
soulsteads-skillstore --store /path/to/private/registry --kind agent \
  token profile-agent --token-file /path/to/private/profile-agent.token
```

Keep that file outside the profile with mode `0600` or `0400`. The client
reads it on the owning machine. The backup requires an agent with
permission to use its own private library. An operator or reviewer token
does not qualify. Use verified HTTPS for a network registry, or an
explicitly selected numeric loopback address for local HTTP.

## Preview and confirm

Prepare an owner-only JSON request outside the profile with these fields.

```json
{
  "schema": 1,
  "operation": "preview",
  "profile": "/path/to/hermes/profile",
  "registry": "https://skillstore.example.org",
  "store_id": "store-0123456789ab",
  "owner": "profile-agent",
  "credential": {
    "kind": "file",
    "path": "/path/to/private/profile-agent.token"
  }
}
```

Pass the request on stdin. The command takes no additional flags or
arguments.

```sh
soulsteads-skillstore tracked bootstrap-hermes < ./preview-request.json
```

Review the returned scope and each skill's safe location, content digest,
file count and status. The registry must authenticate the owner and
return its private skill list before the client scans the profile. If
the profile or its `skills/` directory changes identity during preview,
request a fresh preview. The backup includes validated `SKILL.md` and
supporting file bytes, with file modes normalized to `0644` or `0755`.
Every traversed package path must be portable, including empty
directories and entries excluded from the archive. It reports invalid
packages, legacy flat files and ambiguous names.
Two paths declaring the same registry skill name require operator
resolution. The command rejects a captured package that contains the
active bearer. Ordinary validation also checks for some credential
patterns. Review the selected files for any other private material
before backing them up.

To confirm, change the request's operation to `confirm` and add the
preview's `scope_revision`. Add a nonempty `selection` containing only
the exact preview `candidate_id`, `name`, and `digest` for each chosen
skill. Select up to 32 skills in each confirmation. A bounded preview may
list up to 128 findings. Use fresh preview results for each selection.
A larger scan that exceeds its limits stops before any writes.

A `saved` result means the client independently verified the new private
revision and its archive. `already_backed_up` means revision 1 matches,
even when later revisions exist. An existing different revision 1 is a
`conflict`; a matching later revision does not resolve it. A
`source_changed` package needs a new preview. Failures and conflicts
can appear alongside successful siblings. The workflow adds no pending
review and publishes no release.

## Read back an uncertain result

Change the confirmed request's operation to `readback`, keeping the
original scope and selection. It checks the exact private owner and
archived revision. It can work after the local source has moved or
disappeared. A `confirmed` result verifies the archive's exact content
digest. An `unconfirmed` result means the connector has insufficient
evidence of success. The receipt can still report revision numbers
verified from the registry's history even if archive verification failed.
Keep the receipt and read back before you consider
another write. Confirm the same intent again only after independently
checking its outcome and previewing the unchanged snapshot.

An attached machine can use this same command through its authorized
node-local helper. Keep owner credential paths, registry configuration
and profile paths within that helper. This command does not edit
profiles or set up hooks. For ongoing changes after an initial
backup, explicitly configure the matching named skill and current
private baseline in the [Skillstore Sync plugin guide](automatic-skill-sync.md).
