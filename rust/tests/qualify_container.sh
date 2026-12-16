#!/usr/bin/env bash
# Exercise a locally built unpublished candidate behind a private host port.
set -euo pipefail
umask 077
engine=${1:?supply docker or podman}
image=${2:?supply the local candidate image}
state=$(mktemp -d)
name=skillstore-native-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
cleanup() {
    "$engine" rm -f "$name" >/dev/null 2>&1 || true
    "$engine" volume rm "$name" >/dev/null 2>&1 || true
    rm -rf -- "$state"
}
trap cleanup EXIT
"$engine" volume create "$name" >/dev/null
run() {
    "$engine" run --rm --network none --mount "type=volume,source=$name,target=/data" "$@"
}
run --entrypoint sh "$image" -ec '
    test "$(id -u)" -eq 10001
    test -w /data
    test "$(skillstore --version)" = "$(soulsteads-skillstore --version)"
    ! command -v python3
'
run "$image" init /data/registry --reviewer test-reviewer >/dev/null
run "$image" verify | python3 -c 'import json, sys; assert json.load(sys.stdin)["ok"]'
run "$image" --kind agent token fixture-reader --token-file /data/client.token >/dev/null
"$engine" run -d --name "$name" --mount "type=volume,source=$name,target=/data" \
    -p 127.0.0.1::8765 "$image" serve --host 0.0.0.0 --port 8765 --private-read >/dev/null
address=$("$engine" port "$name" 8765/tcp)
[[ $address =~ ^127\.0\.0\.1:[0-9]+$ ]] || exit 1
"$engine" cp "$name:/data/client.token" "$state/client.token"
chmod 0600 "$state/client.token"
python3 - "$address" "$state/client.token" <<'PY'
import json
from pathlib import Path
import sys
import time
import urllib.error
import urllib.request

url = "http://" + sys.argv[1]
for _ in range(40):
    try:
        with urllib.request.urlopen(url + "/v1/health", timeout=1) as response:
            assert json.load(response)["service"] == "skillstore"
        break
    except OSError:
        time.sleep(.25)
else:
    raise AssertionError("container listener did not become ready")
payload = json.dumps({"method": "list_skills", "params": {}}).encode()
headers = {"Content-Type": "application/json"}
request = urllib.request.Request(url + "/v1/rpc", data=payload, headers=headers)
try:
    urllib.request.urlopen(request, timeout=5)
except urllib.error.HTTPError as error:
    assert error.code in (401, 403)
else:
    raise AssertionError("private listener allowed anonymous access")
headers["Authorization"] = "Bearer " + Path(sys.argv[2]).read_text().strip()
with urllib.request.urlopen(urllib.request.Request(url + "/v1/rpc", data=payload, headers=headers), timeout=5) as response:
    assert json.load(response)["result"] == []
print("PASS: native OCI image has no Python runtime and requires bearer auth")
PY
"$engine" stop --time 5 "$name" >/dev/null
