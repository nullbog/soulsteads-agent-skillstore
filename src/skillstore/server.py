"""HTTP access to a store for clients that should not have the directory itself.

One endpoint, ``POST /v1/rpc`` with ``{"method": ..., "params": {...}}``,
exposes the same operations as :class:`skillstore.store.LocalStore`. The
caller's identity always comes from its bearer token, never from request
parameters, so a client holding only a submitter token cannot review.
"""

from __future__ import annotations

import base64
import hashlib
import json
import re
import secrets
import sys
from http.cookies import CookieError, SimpleCookie
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Lock
from time import monotonic

from . import __version__
from .errors import (
    Conflict,
    IntegrityError,
    NotFound,
    NotReviewed,
    PermissionDenied,
    SkillstoreError,
    UsageError,
    ValidationFailed,
)
from .store import LocalStore, now, read_json, write_json
from .agent_library import AgentLibrary, actor_id

MAX_BODY = 40 * 1024 * 1024
BROWSER_PATH = '/v1/browser/'
BROWSER_COOKIE_PREFIX = 'skillstore_session_'
BROWSER_TTL = 8 * 60 * 60
MAX_BROWSER_SESSIONS = 1024

# method -> (access, allowed parameter names)
METHODS = {
    "info": ("read", ()),
    "list_skills": ("read", ("query", "include_unreviewed")),
    "skill_info": ("read", ("name",)),
    "release": ("read", ("name", "version")),
    "skill_instructions": ("read", ("name", "version", "digest")),
    "package": ("read", ("name", "version")),
    "diff": ("read", ("name", "from_version", "to_version")),
    "list_proposals": ("read", ("skill", "status")),
    "proposal": ("read", ("proposal_id",)),
    "proposal_diff": ("read", ("proposal_id",)),
    "audit": ("read", ("limit", "subject")),
    "verify": ("read", ()),
    "submit": ("write", ("package_b64", "version", "source", "changelog")),
    "propose": ("write", ("package_b64", "skill", "rationale", "base_version", "source")),
    "review": ("write", ("name", "version", "decision", "note")),
    "withdraw": ("write", ("name", "version", "reason")),
    "decide_proposal": ("write", ("proposal_id", "decision", "note", "version", "changelog")),
}

TRACKED_METHODS = {
    'tracked_access': (),
    'tracked_owners': ('after_owner',),
    'tracked_list': ('owner', 'after_name'),
    'tracked_history': ('owner', 'name', 'before_revision'),
    'tracked_package': ('owner', 'name', 'revision'),
    'tracked_save': ('owner', 'package_b64', 'expected_revision'),
    'tracked_submit': ('owner', 'name', 'revision', 'version', 'guard_version'),
    'tracked_reviews': ('after_id',),
    'tracked_review_package': ('id',),
    'tracked_review_instructions': ('id', 'digest'),
    'tracked_review_context': ('id',),
    'tracked_decide': ('id', 'decision', 'note'),
}

HTTP_STATUS = {
    ValidationFailed: 422,
    Conflict: 409,
    IntegrityError: 500,
    NotReviewed: 409,
    PermissionDenied: 403,
    NotFound: 404,
    UsageError: 400,
}


# ---------------------------------------------------------------- tokens


def _tokens_path(store_root: Path) -> Path:
    return Path(store_root) / "access" / "tokens.json"


def _hash(token: str) -> str:
    return hashlib.sha256(token.encode()).hexdigest()


def load_tokens(store_root: Path) -> dict:
    path = _tokens_path(store_root)
    return read_json(path) if path.is_file() else {}


def add_token(store_root: Path, actor: str, kind: str = "human", *, tracked_operator=False) -> str:
    """Create an access token. Only its SHA-256 is stored; the value is shown once."""
    if kind not in ("human", "agent", "service"):
        raise UsageError("kind must be human, agent or service")
    if tracked_operator:
        if kind != 'human':
            raise UsageError('the tracked-skills operator grant requires a human token')
        actor_id(actor)
    token = "sks_" + secrets.token_urlsafe(24)
    store = LocalStore(store_root)
    with store._lock():
        tokens = load_tokens(store_root)
        tokens[_hash(token)] = {"actor": actor, "kind": kind, "created_at": now()}
        if tracked_operator:
            tokens[_hash(token)]['tracked_operator'] = True
        write_json(_tokens_path(store_root), tokens)
        _tokens_path(store_root).chmod(0o600)
    return token


def revoke_tokens(store_root: Path, actor: str) -> int:
    store = LocalStore(store_root)
    with store._lock():
        tokens = load_tokens(store_root)
        keep = {h: t for h, t in tokens.items() if t["actor"] != actor}
        write_json(_tokens_path(store_root), keep)
    return len(tokens) - len(keep)


# ---------------------------------------------------------------- dispatch


def dispatch(store: LocalStore, method: str, params: dict, actor: dict | None):
    if method in TRACKED_METHODS:
        library = AgentLibrary(store, actor)
        if set(params) - set(TRACKED_METHODS[method]):
            raise UsageError(f'unknown parameters for {method}')
        try:
            result = getattr(library, method)(**params)
        except TypeError as exc:
            raise UsageError(f'bad parameters for {method}') from exc
        return {'package_b64': base64.b64encode(result).decode()} if isinstance(result, bytes) else result
    if method not in METHODS:
        raise UsageError(f"unknown method {method!r}")
    access, allowed = METHODS[method]
    unknown = set(params) - set(allowed)
    if unknown:
        raise UsageError(f"unknown parameters for {method}: {sorted(unknown)}")
    kwargs = dict(params)
    if "package_b64" in kwargs:
        try:
            kwargs["package_bytes"] = base64.b64decode(kwargs.pop("package_b64"), validate=True)
        except (ValueError, TypeError):
            raise UsageError("package_b64 is not valid base64")
    if access == "write":
        if actor is None:
            raise PermissionDenied(f"{method} requires an access token")
        kwargs["actor"] = actor
    try:
        result = getattr(store, method)(**kwargs)
    except TypeError as exc:
        raise UsageError(f"bad parameters for {method}: {exc}")
    if isinstance(result, bytes):
        return {"package_b64": base64.b64encode(result).decode()}
    return result


class Handler(BaseHTTPRequestHandler):
    server_version = f"skillstore/{__version__}"
    store: LocalStore
    require_token_for_read = False
    quiet = False

    def log_message(self, fmt, *args):  # noqa: D401 - stdlib signature
        if not self.quiet:
            sys.stderr.write("%s %s\n" % (now(), fmt % args))

    def _send(self, status: int, payload: dict, *, cookie: str | None = None) -> None:
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header('Cache-Control', 'no-store')
        if cookie is not None:
            self.send_header('Set-Cookie', cookie)
        self.end_headers()
        self.wfile.write(body)

    def _bearer_digest(self) -> str | None:
        header = self.headers.get("Authorization", "")
        if not header:
            return None
        if not header.startswith("Bearer "):
            raise PermissionDenied("unsupported Authorization scheme")
        return _hash(header[7:].strip())

    def _token_actor(self, digest: str) -> dict:
        entry = load_tokens(self.store.root).get(digest)
        if not entry:
            raise PermissionDenied("unknown or revoked access token")
        return {"actor": entry["actor"], "kind": entry["kind"], "authenticated": True,
                'tracked_operator': entry.get('tracked_operator') is True}

    def _actor(self) -> dict | None:
        digest = self._bearer_digest()
        return self._token_actor(digest) if digest else None

    def _browser_cookie(self, selector: str) -> str:
        try:
            cookie = SimpleCookie(self.headers.get('Cookie', '')).get(BROWSER_COOKIE_PREFIX + selector)
        except CookieError:
            return ''
        return cookie.value if cookie else ''

    def _set_browser_cookie(self, selector: str, value: str, max_age: int) -> str:
        return (f'{BROWSER_COOKIE_PREFIX}{selector}={value}; Path={BROWSER_PATH}; '
                f'Secure; HttpOnly; SameSite=Strict; Max-Age={max_age}')

    def _browser_request(self, action: str) -> None:
        # Every browser request needs a non-simple header. No CORS access is granted.
        selector = self.headers.get('X-Skillstore-Session')
        if not selector or self.headers.get('Sec-Fetch-Site', 'same-origin') != 'same-origin':
            raise PermissionDenied('this action requires a same-origin browser request')
        if action == 'session':
            digest = self._bearer_digest()
            if selector != 'connect' or not digest:
                raise PermissionDenied('an access token is required to connect')
            self._token_actor(digest)
            key, selector = secrets.token_urlsafe(32), secrets.token_urlsafe(24)
            with self.browser_lock:
                now_seconds = monotonic()
                for old_key, (_, _, expiry) in list(self.browser_sessions.items()):
                    if expiry <= now_seconds:
                        del self.browser_sessions[old_key]
                if len(self.browser_sessions) >= MAX_BROWSER_SESSIONS:
                    del self.browser_sessions[next(iter(self.browser_sessions))]
                self.browser_sessions[key] = (selector, digest, now_seconds + BROWSER_TTL)
            self._send(200, {'ok': True, 'selector': selector},
                       cookie=self._set_browser_cookie(selector, key, BROWSER_TTL))
            return

        if not re.fullmatch(r'[A-Za-z0-9_-]{32}', selector):
            raise PermissionDenied('invalid browser session selector')
        # Read the complete RPC before checking its authority. Receiving a body
        # can block while this session expires, signs out, or loses its grant.
        rpc = self._read_rpc() if action == 'rpc' else None
        key = self._browser_cookie(selector)
        with self.browser_lock:
            lease = self.browser_sessions.get(key)
            if lease and lease[0] == selector:
                if action == 'logout' or lease[2] <= monotonic():
                    del self.browser_sessions[key]
            else:
                lease = None
        if action == 'logout':
            self._send(200, {'ok': True}, cookie=self._set_browser_cookie(selector, '', 0))
            return
        try:
            if lease is None or lease[2] <= monotonic():
                raise PermissionDenied('browser session expired')
            actor = self._token_actor(lease[1])
        except PermissionDenied:
            self._send(401, {'ok': False, 'message': 'Session ended. Connect again.'})
            return
        self._rpc(actor, *rpc)

    def do_GET(self):
        from . import web

        if asset := web.ASSETS.get(self.path):
            filename, content_type = asset
            body = (web.ROOT / filename).read_bytes()
            self.send_response(200)
            self.send_header("Content-Type", content_type + "; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("Referrer-Policy", "no-referrer")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Content-Security-Policy", web.CSP)
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/v1/health":
            self._send(200, {"ok": True, "service": "skillstore", "version": __version__, "store_id": self.store.config()["store_id"]})
        else:
            self._send(404, {"ok": False, "error": "not_found", "message": "use POST /v1/rpc"})

    def do_POST(self):
        try:
            if self.path in (BROWSER_PATH + 'session', BROWSER_PATH + 'logout', BROWSER_PATH + 'rpc'):
                self._browser_request(self.path.removeprefix(BROWSER_PATH))
                return
            if self.path != "/v1/rpc":
                raise NotFound("use POST /v1/rpc")
            method, params = self._read_rpc()
            actor = self._actor()
            if actor is None and self.require_token_for_read:
                raise PermissionDenied("this store requires an access token")
            self._rpc(actor, method, params)
        except SkillstoreError as exc:
            self._send(HTTP_STATUS.get(type(exc), 500), exc.to_dict())
        except Exception as exc:  # never leak a traceback to clients
            sys.stderr.write(f"{now()} internal error: {exc!r}\n")
            self._send(500, {"ok": False, "error": "error", "message": "internal server error"})

    def _read_rpc(self) -> tuple[str, dict]:
        length = int(self.headers.get("Content-Length") or 0)
        if length <= 0 or length > MAX_BODY:
            raise UsageError("request body missing or too large")
        try:
            request = json.loads(self.rfile.read(length))
            method, params = request["method"], request.get("params") or {}
            if not isinstance(params, dict):
                raise TypeError
        except (ValueError, KeyError, TypeError):
            raise UsageError('body must be JSON: {"method": "...", "params": {...}}')
        return method, params

    def _rpc(self, actor: dict | None, method: str, params: dict) -> None:
        self._send(200, {"ok": True, "result": dispatch(self.store, method, params, actor)})


def make_server(store_root: str, host: str = "127.0.0.1", port: int = 0, require_token_for_read: bool = False, quiet: bool = False):
    handler = type("BoundHandler", (Handler,), {"store": LocalStore(store_root), "require_token_for_read": require_token_for_read, "quiet": quiet,
                                               "browser_sessions": {}, "browser_lock": Lock()})
    return ThreadingHTTPServer((host, port), handler)


def serve(store_root: str, host: str, port: int, require_token_for_read: bool = False) -> None:
    httpd = make_server(store_root, host, port, require_token_for_read)
    sys.stderr.write(f"skillstore serving {Path(store_root).resolve()} on http://{host}:{httpd.server_address[1]}\n")
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        httpd.server_close()
