#!/usr/bin/env bash
# Keep the whole entrypoint in one compound command: an interrupted download
# cannot run it before Bash parses the closing brace.
{
  [[ $# -eq 0 ]] || { printf '%s\n' 'This installer takes no arguments.' >&2; exit 2; }
  installer=$(curl -qfsSL --proto '=https' --proto-redir '=https' \
    --connect-timeout 15 --max-time 90 \
    'https://raw.githubusercontent.com/soulsteads/soulsteads-agent-skillstore/main/install.sh') || exit 1
  [[ -n $installer ]] || { printf '%s\n' 'Installer download was empty.' >&2; exit 1; }
  exec bash -s -- '--service' <<< "$installer"
}
