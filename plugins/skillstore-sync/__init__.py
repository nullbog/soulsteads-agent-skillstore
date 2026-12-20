"""Hermes lifecycle adapter for private Skillstore revision reconciliation."""

import json
import logging
import os
from pathlib import Path
import re
import subprocess
import sys
from threading import Lock

from hermes_constants import get_hermes_home


_LOG = logging.getLogger(__name__)
_STATUSES = {
    "baseline-changed", "conflict", "invalid-credential", "invalid-registry-receipt",
    "invalid-registry-request", "invalid-skill", "local-check-failed", "permission-denied",
    "registry-unavailable", "remote-drift", "revision-limit", "save-candidates-limit", "state-limit", "unsafe-file",
    "unstable-file", "validation-rejected", "review-candidates-limit", "review-version-conflict",
    "review-guard-unsupported",
    "discovery-directory-changed", "discovery-directory-unavailable", "discovery-directory-limit",
    "discovery-skill-limit", "discovery-path-mismatch",
}


def _settings(ctx):
    profile = get_hermes_home()
    request = {
        "schema": 1, "profile": str(profile), "scope": "hermes-profile", "root": str(profile),
        "state_dir": str(profile / "skillstore-sync"),
    }
    request.update({key: ctx.get_config(key) for key in ("registry", "owner", "token_file", "executable", "skills")})
    discovery = ctx.get_config("discovery")
    if discovery is not None:
        request["discovery"] = discovery
        if request["skills"] is None:
            request["skills"] = {}
    default = [sys.executable, str(Path(__file__).with_name("sync.py"))]
    command = ctx.get_config("reconcile_command", default)
    if (not isinstance(command, list) or not 1 <= len(command) <= 2 or
            not isinstance(command[0], str) or not command[0].startswith("/") or
            any(not isinstance(part, str) or "\x00" in part for part in command) or
            (len(command) == 2 and not (command[1].startswith("/") or command[1] == "auto-sync"))):
        raise ValueError("invalid Skillstore reconciliation command")
    return command, request


def _reconcile(ctx, *, prepare=False):
    command, request = _settings(ctx)
    if prepare:
        request["prepare"] = True
    env = {key: os.environ[key] for key in ("PATH", "HOME", "LANG", "LC_ALL", "SSL_CERT_FILE", "SSL_CERT_DIR")
           if key in os.environ}
    result = subprocess.run(command, input=json.dumps(request), text=True, env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=2 if prepare else 25, check=False)
    if result.returncode:
        raise ValueError("Skillstore sync could not read its configuration, credential, or journal.")
    receipt = json.loads(result.stdout)
    if receipt == {"status": "busy"}:
        return False if prepare else "Skillstore reconciliation is already running."
    if not isinstance(receipt, dict) or (not prepare and not isinstance(receipt.get("skills"), dict)):
        raise ValueError("Skillstore sync returned an invalid receipt.")
    discovery = receipt.get("discovery")
    if isinstance(discovery, dict) and isinstance(discovery.get("status"), str) and discovery["status"] in _STATUSES:
        _LOG.warning("Skillstore discovery: %s.", discovery["status"])
    if prepare:
        return isinstance(discovery, dict) and discovery.get("status") == "ready"
    for name, outcome in receipt["skills"].items():
        if isinstance(name, str) and re.fullmatch(r"[a-z0-9-]{1,64}", name) and isinstance(outcome, dict):
            status = outcome.get("status")
            if isinstance(status, str) and status in _STATUSES:
                if status == "review-version-conflict":
                    _LOG.warning("Skillstore sync for %s: this review version is already bound. Choose an unused version.", name)
                elif status == "review-guard-unsupported":
                    _LOG.warning("Skillstore sync for %s: upgrade the registry and sync helper to resume automatic review.", name)
                else:
                    _LOG.warning("Skillstore sync for %s: %s.", name, status)
    return "Checked enrolled skills for private Skillstore revisions."


def register(ctx):
    if ctx.get_config("auto_sync", False) is not True:
        return
    active = Lock()
    prepared = False

    def observe(_idle=None, **_kwargs):
        if ctx.get_config("auto_sync", False) is not True or not active.acquire(blocking=False):
            return
        try:
            return _reconcile(ctx)
        except (ValueError, OSError, subprocess.TimeoutExpired):
            _LOG.warning("Skillstore sync could not finish. Check the profile configuration and registry.")
        finally:
            active.release()

    def before_tool(tool_name, **_kwargs):
        nonlocal prepared
        if (prepared or tool_name != "skill_manage" or ctx.get_config("auto_sync", False) is not True or
                ctx.get_config("discovery") is None or not active.acquire(blocking=False)):
            return
        try:
            prepared = _reconcile(ctx, prepare=True)
        except (ValueError, OSError, subprocess.TimeoutExpired):
            _LOG.warning("Skillstore could not prepare discovery before the skill edit.")
        finally:
            active.release()

    def after_tool(tool_name, result, status=None, **_kwargs):
        if tool_name != "skill_manage" or status not in (None, "ok"):
            return
        try:
            data = json.loads(result) if isinstance(result, str) else result
        except ValueError:
            return
        # Individual changes in a native batch may later be rolled back.
        if (isinstance(data, dict) and data.get("success") is True and "error" not in data and
                data.get("staged", False) is False):
            observe()

    def after_curator(dry_run=None, **_kwargs):
        if dry_run is False:
            observe()

    ctx.register_hook("post_tool_call", after_tool)
    if ctx.get_config("discovery") is not None:
        ctx.register_hook("pre_tool_call", before_tool)
    ctx.register_hook("post_curator_run", after_curator)
    ctx.register_hook("on_session_start", observe)
    idle_task = getattr(ctx, "register_idle_task", None)
    if callable(idle_task):
        idle_task("reconcile", observe, interval_hours=1, min_idle_hours=5 / 60, first_run="immediate")
    else:
        _LOG.warning("Skillstore idle reconciliation requires Hermes plugin idle-task support.")
