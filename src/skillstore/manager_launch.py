"""Opt-in, same-UID Manager launch for the stable registry dashboard."""

from __future__ import annotations

import json
import os
import re
import secrets
import socket
import stat
import struct
import sys
import threading
import time
from contextlib import contextmanager
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from socketserver import UnixStreamServer
from urllib.parse import parse_qsl

from .errors import SkillstoreError
from .server import (
    HTTP_STATUS,
    MAX_BODY,
    TRACKED_METHODS,
    _hash,
    access_actor,
    dispatch,
)

MANAGER_ORIGIN_ENV = 'SOULSTEADS_SKILLSTORE_DASHBOARD_MANAGER_ORIGIN'
LAUNCH_SOCKET_ENV = 'SOULSTEADS_SKILLSTORE_DASHBOARD_LAUNCH_SOCKET'
ISSUE_PATH = '/login/manager/issue'
COOKIE_PATH = '/login/manager/'
REDEEM_PATH = COOKIE_PATH + 'redeem'
CONNECT_PATH = COOKIE_PATH + 'session/connect'
RPC_PATH = COOKIE_PATH + 'session/rpc'
LOGOUT_PATH = COOKIE_PATH + 'session/logout'
SECRET = re.compile(r'[A-Za-z0-9_-]{43}')
TICKET_TTL = 20
TICKET_LIMIT = 32
SESSION_TTL = 8 * 60 * 60
SESSION_LIMIT = 32

# This is the browser's current surface, not an alias for the machine RPC.
# New machine methods do not automatically gain cookie authentication.
BROWSER_METHODS = frozenset({
    'info', 'list_skills', 'skill_info', 'release', 'skill_instructions', 'package', 'diff',
    'list_proposals', 'proposal', 'proposal_diff', 'audit', 'verify', 'submit', 'propose',
    'review', 'withdraw', 'decide_proposal', 'tracked_access', 'tracked_owners', 'tracked_list',
    'tracked_history', 'tracked_package', 'tracked_save', 'tracked_submit', 'tracked_reviews',
    'tracked_review_package', 'tracked_review_instructions', 'tracked_review_context', 'tracked_decide',
})


@dataclass(frozen=True, repr=False)
class Access:
    key_digest: str
    actor: str
    kind: str
    tracked_operator: bool
    review: bool
    self_review: bool

    def native_actor(self):
        return {'actor': self.actor, 'kind': self.kind, 'authenticated': True,
                'tracked_operator': self.tracked_operator}


@dataclass(frozen=True, repr=False)
class BrowserSession:
    deadline: float
    access: Access
    selector: str


class BrowserRejection(Exception):
    def __init__(self, status, message):
        self.status, self.message = status, message


def signed_out():
    return BrowserRejection(401, 'Connect to the registry again.')


def exact_header(headers, name, value):
    return headers.get_all(name) == [value]


def canonical_origin(value):
    match = re.fullmatch(r'http://127\.0\.0\.1:([1-9][0-9]{0,4})', value)
    return bool(match and int(match[1]) != 80 and int(match[1]) <= 65535)


def _trusted_parent(path):
    """Walk the literal chain top-down; only root and our trusted UID can rebind it."""
    uid = os.geteuid()
    for parent in reversed(path.parents):
        info = parent.lstat()
        # Root's sticky directory protects a *trusted-owned* next component.
        protected = not info.st_mode & 0o022 or (info.st_uid == 0 and info.st_mode & stat.S_ISVTX)
        if not stat.S_ISDIR(info.st_mode) or info.st_uid not in (0, uid) or not protected:
            raise ValueError('Manager launch socket requires trusted directory ancestry')
    if info.st_uid != uid or stat.S_IMODE(info.st_mode) != 0o700:
        raise ValueError('Manager launch socket parent must be owned by the service UID with mode 0700')


class IssueHandler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, fmt, *args):
        # Never log native credential-bearing requests, even on parser errors.
        pass

    def _reply(self, status, payload):
        self.close_connection = True
        body = json.dumps(payload, separators=(',', ':')).encode('ascii')
        self.send_response(status)
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Connection', 'close')
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def send_error(self, code, message=None, explain=None):
        self._reply(code, {'error': 'launch request rejected'})

    def handle_expect_100(self):
        self.send_error(400)
        return False

    def do_POST(self):
        state = self.server
        if self.path != ISSUE_PATH:
            self.send_error(404)
        elif (self.raw_requestline != b'POST /login/manager/issue HTTP/1.1\r\n' or 'Origin' in self.headers
              or not exact_header(self.headers, 'Host', state.authority)):
            self.send_error(403)
        elif (self.headers.defects or self.headers.get_all('Content-Length') not in (None, ['0'])
              or any(h in self.headers for h in ('Transfer-Encoding', 'Expect'))):
            self.send_error(400)
        else:
            auth = self.headers.get_all('Authorization') or []
            match = len(auth) == 1 and re.fullmatch(r'Bearer ([!-~]{1,256})', auth[0])
            if not match:
                self.send_error(401)
                return
            try:
                status, result = state.issue(_hash(match[1]))
            except Exception:  # noqa: BLE001 - Never report credential-bearing parser context.
                self.send_error(503)
                return
            self._reply(status, result)


class ManagerLaunch(UnixStreamServer):
    browser_paths = frozenset({REDEEM_PATH, CONNECT_PATH, RPC_PATH, LOGOUT_PATH})

    def __init__(self, filename, authority, origin, store):
        self.path = Path(filename)
        if (not self.path.is_absolute() or not self.path.name or str(self.path) != filename
                or '..' in self.path.parts or self.path.anchor != '/'):
            raise ValueError('Manager launch socket requires a canonical absolute path')
        _trusted_parent(self.path)
        self.authority, self.manager_origin, self.store = authority, origin, store
        self.dashboard_origin = f'http://{authority}'
        self.cookie_name = 'soulsteads_skillstore_' + authority.split(':')[1]
        self.tickets = {}
        self.sessions = {}
        self.bound = None
        super().__init__(filename, IssueHandler, bind_and_activate=False)
        try:
            self.server_bind()  # Never replace an existing node, including a stale socket.
            info = self.path.lstat()
            self.bound = info.st_dev, info.st_ino
            self.path.chmod(0o600)  # The parent already excludes all other UIDs.
            self.server_activate()
            if not self.available():
                raise ValueError('Manager launch socket did not pass admission')
        except BaseException:
            self.server_close()
            raise

    def available(self):
        try:
            _trusted_parent(self.path)
            info = self.path.lstat()
            return (self.bound == (info.st_dev, info.st_ino) and stat.S_ISSOCK(info.st_mode)
                    and info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o600
                    and info.st_nlink == 1)
        except (OSError, ValueError):
            return False

    def verify_request(self, request, client_address):
        try:
            credentials = struct.Struct('iII')  # Linux ucred: pid_t, uid_t, gid_t
            _, uid, _ = credentials.unpack(request.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, credentials.size))
            return uid == os.geteuid() and self.available()
        except OSError:
            return False

    def get_request(self):
        request, address = super().get_request()
        request.settimeout(2)
        return request, address

    def handle_error(self, request, client_address):
        # No tracebacks from the credential-bearing listener.
        pass

    def server_close(self):
        super().server_close()
        if self.bound is not None:
            try:
                _trusted_parent(self.path)
                info = self.path.lstat()
                if self.bound == (info.st_dev, info.st_ino):
                    self.path.unlink()
            except (OSError, ValueError):
                pass
            self.bound = None

    def issue(self, key_digest):
        with self.store._lock():
            if not self.available():
                return 503, {'error': 'launch unavailable'}
            access = self.current_access(key_digest)
            if access is None:
                return 401, {'error': 'invalid registry access key'}
            now = time.monotonic()
            self.tickets = {k: v for k, v in self.tickets.items() if v[0] > now}
            if len(self.tickets) >= TICKET_LIMIT:
                return 429, {'error': 'launch capacity reached'}
            ticket = secrets.token_urlsafe(32)
            self.tickets[_hash(ticket)] = (now + TICKET_TTL, access)
            return 200, {'ticket': ticket}

    def current_access(self, key_digest):
        actor = access_actor(self.store, key_digest)
        if (actor is None or not isinstance(actor['actor'], str) or not actor['actor']
                or actor['kind'] not in ('human', 'agent', 'service')):
            return None
        who, kind = actor['actor'], actor['kind']
        policy = self.store.config()['policy']
        review = who in policy['reviewers']
        # In addition, the private library independently requires a human for review.
        review = review and (kind != 'agent' or bool(policy.get('allow_agent_review')))
        return Access(key_digest, who, kind, kind == 'human' and actor['tracked_operator'],
                      review, review and bool(policy.get('allow_self_review')))

    def advertised(self, request):
        return exact_header(request.headers, 'Host', self.authority) and self.available()

    def cookie_digest(self, headers):
        matches = []
        for value in headers.get_all('Cookie', []):
            for part in value.split(';'):
                name, _, token = part.strip().partition('=')
                if name == self.cookie_name:
                    matches.append(token)
        if len(matches) == 1 and SECRET.fullmatch(matches[0]):
            return _hash(matches[0])
        return None

    def redeem(self, request, data):
        try:
            values = parse_qsl(data.decode('ascii'), strict_parsing=True, max_num_fields=1,
                               encoding='ascii', errors='strict')
        except ValueError:
            raise BrowserRejection(400, 'Invalid launch ticket.') from None
        if len(values) != 1 or values[0][0] != 'ticket' or not SECRET.fullmatch(values[0][1]):
            raise BrowserRejection(400, 'Invalid launch ticket.')
        with self.store._lock():
            now = time.monotonic()
            entry = self.tickets.pop(_hash(values[0][1]), None)
            if (entry is None or entry[0] <= now or not self.available()
                    or entry[1] != self.current_access(entry[1].key_digest)):
                raise signed_out()
            self.sessions = {k: v for k, v in self.sessions.items() if v.deadline > now}
            previous = self.cookie_digest(request.headers)
            self.sessions.pop(previous, None)
            if len(self.sessions) >= SESSION_LIMIT:
                del self.sessions[min(self.sessions, key=lambda key: self.sessions[key].deadline)]
            token = secrets.token_urlsafe(32)
            self.sessions[_hash(token)] = BrowserSession(now + SESSION_TTL, entry[1], secrets.token_urlsafe(32))
        return f'{self.cookie_name}={token}; Path={COOKIE_PATH}; Max-Age={SESSION_TTL}; Secure; HttpOnly; SameSite=Strict'

    def browser_session(self, digest, selector=None):
        # Caller must hold the registry lock; the same lock protects token changes.
        entry = self.sessions.get(digest)
        if entry is None or not self.available():
            raise signed_out()
        if selector is not None and not secrets.compare_digest(entry.selector, selector):
            raise signed_out()
        if entry.deadline <= time.monotonic() or entry.access != self.current_access(entry.access.key_digest):
            self.sessions.pop(digest, None)
            raise signed_out()
        return entry

    def browser_operation(self, path, digest, selector, data):
        if path == RPC_PATH:
            method, params = rpc_input(data)
        with self.store._lock():
            entry = self.browser_session(digest, selector)
            if path == CONNECT_PATH:
                return 200, {'session': entry.selector}
            if path == LOGOUT_PATH:
                # Do not clear the browser cookie in a potentially delayed response:
                # another redemption may already have replaced it in this browser.
                del self.sessions[digest]
                return 204, None
            actor = entry.access.native_actor()
            if method not in TRACKED_METHODS or method == 'tracked_access':
                return 200, {'ok': True, 'result': dispatch(self.store, method, params, actor)}

        @contextmanager
        def authority():
            with self.store._lock():
                if self.browser_session(digest, selector) is not entry:
                    raise signed_out()
                yield

        # The private tracked writer may wait on SQLite. Re-admit the session
        # after that wait and hold its authority through the native transaction.
        result = dispatch(self.store, method, params, actor, tracked_authority=authority)
        return 200, {'ok': True, 'result': result}

    def browser_post(self, request):
        request.close_connection = True
        path, headers = request.path, request.headers
        redeem = path == REDEEM_PATH
        extra = [('Vary', 'Origin')] if redeem else []
        try:
            expected_origin = self.manager_origin if redeem else self.dashboard_origin
            if (not exact_header(headers, 'Host', self.authority)
                    or not exact_header(headers, 'Origin', expected_origin)
                    or request.raw_requestline != f'POST {path} HTTP/1.1\r\n'.encode('ascii')
                    or 'Authorization' in headers):
                raise BrowserRejection(403, 'Use the configured local origin.')
            if redeem:
                extra += [('Access-Control-Allow-Origin', expected_origin), ('Access-Control-Allow-Credentials', 'true')]
            if not self.available():
                raise BrowserRejection(503, 'Manager launch is unavailable.')
            if redeem:
                data = read_body(request, 'application/x-www-form-urlencoded', 160)
                extra.append(('Set-Cookie', self.redeem(request, data)))
                status, payload = 204, None
            else:
                digest, selector = self.cookie_digest(headers), None
                if digest is None:
                    raise signed_out()
                if path != CONNECT_PATH:
                    candidate = headers.get_all('X-Skillstore-Session', [])
                    if len(candidate) != 1 or not SECRET.fullmatch(candidate[0]):
                        raise signed_out()
                    selector = candidate[0]
                data = read_body(request, 'application/json', MAX_BODY if path == RPC_PATH else 2)
                if path != RPC_PATH and data != b'{}':
                    raise BrowserRejection(400, 'Expected an empty JSON object.')
                status, payload = self.browser_operation(path, digest, selector, data)
        except BrowserRejection as exc:
            status, payload = exc.status, {'ok': False, 'message': exc.message}
        except SkillstoreError as exc:
            status, payload = HTTP_STATUS.get(type(exc), 500), exc.to_dict()
        except Exception:  # noqa: BLE001 - Keep internal failure details off the wire and logs.
            # Never include request bodies, headers, or credentials in diagnostics.
            status, payload = 500, {'ok': False, 'message': 'Registry request failed.'}
        request._send(status, payload, headers=extra)


def read_body(request, media_type, limit):
    headers = request.headers
    lengths, types = headers.get_all('Content-Length', []), headers.get_all('Content-Type', [])
    if (headers.defects or any(h in headers for h in ('Transfer-Encoding', 'Expect'))
            or len(lengths) != 1 or not re.fullmatch(r'[1-9][0-9]{0,8}', lengths[0])):
        raise BrowserRejection(400, 'Invalid body length.')
    length = int(lengths[0])
    if length > limit:
        raise BrowserRejection(413, 'Request body is too large.')
    if (len(types) != 1 or not re.fullmatch(re.escape(media_type) + r'(?:;[ \t]*charset=utf-8)?',
                                           types[0], flags=re.IGNORECASE | re.ASCII)):
        raise BrowserRejection(415, 'Invalid request content type.')
    request.connection.settimeout(5)
    try:
        data = request.rfile.read(length)
    except TimeoutError:
        raise BrowserRejection(408, 'Request body timed out.') from None
    if len(data) != length:
        raise BrowserRejection(400, 'Incomplete request body.')
    return data


def rpc_input(data):
    try:
        value = json.loads(data)
    except (ValueError, RecursionError):
        raise BrowserRejection(400, 'Invalid dashboard RPC body.') from None
    if (not isinstance(value, dict) or set(value) != {'method', 'params'}
            or not isinstance(value['method'], str) or not isinstance(value['params'], dict)):
        raise BrowserRejection(400, 'Invalid dashboard RPC body.')
    if value['method'] not in BROWSER_METHODS:
        raise BrowserRejection(403, 'Method is not available for dashboard sessions.')
    return value['method'], value['params']


def configuration(host, port):
    origin, filename = os.environ.get(MANAGER_ORIGIN_ENV), os.environ.get(LAUNCH_SOCKET_ENV)
    if origin is None and filename is None:
        return None
    dashboard = f'http://127.0.0.1:{port}'
    if (host != '127.0.0.1' or not filename or not canonical_origin(origin or '')
            or (port != 0 and not canonical_origin(dashboard)) or origin == dashboard
            or sys.platform != 'linux' or not hasattr(socket, 'SO_PEERCRED')):
        raise ValueError('Manager launch requires both settings, Linux peer credentials, '
                         'and distinct canonical http://127.0.0.1:PORT origins')
    return filename, origin


def start(httpd, store, config):
    filename, origin = config
    authority = f'{httpd.server_address[0]}:{httpd.server_port}'
    if origin == f'http://{authority}':
        raise ValueError('Manager launch requires distinct dashboard and Manager origins')
    listener = ManagerLaunch(filename, authority, origin, store)
    worker = threading.Thread(target=listener.serve_forever, kwargs={'poll_interval': 0.1}, daemon=True)
    try:
        worker.start()
    except BaseException:
        listener.server_close()
        raise
    return listener, worker
