"""Qualify the registry client's HTTPS and bearer-token behavior on loopback."""

import shutil
import ssl
import subprocess
from pathlib import Path
from threading import Thread
from typing import cast

import pytest

from skillstore.errors import PermissionDenied, SkillstoreError
from skillstore.remote import RemoteStore
from skillstore.server import Handler, add_token, make_server, revoke_tokens
from skillstore.store import LocalStore


def self_signed_certificate(directory: Path) -> tuple[Path, Path]:
    openssl = shutil.which('openssl')
    if openssl is None:
        pytest.skip('HTTPS qualification requires the openssl CLI')
    assert openssl is not None
    cert, key = directory / 'registry.pem', directory / 'registry-key.pem'
    # Explicit config also works with openssl versions without req -addext.
    config = directory / 'openssl.cnf'
    config.write_text(
        '[req]\nprompt = no\ndistinguished_name = dn\nx509_extensions = ext\n'
        '[dn]\nCN = Skillstore test registry\n'
        '[ext]\nsubjectAltName = IP:127.0.0.1\nbasicConstraints = critical,CA:TRUE\n'
        'keyUsage = critical,digitalSignature,keyEncipherment,keyCertSign\n'
    )
    subprocess.run([
        openssl, 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
        '-config', str(config), '-keyout', str(key), '-out', str(cert),
    ], check=True, capture_output=True, timeout=15)
    return cert, key


@pytest.fixture
def tls_registry(tmp_path, monkeypatch):
    cert, key = self_signed_certificate(tmp_path)
    empty_ca_dir = tmp_path / 'empty-ca'
    empty_ca_dir.mkdir()
    monkeypatch.setenv('SSL_CERT_DIR', str(empty_ca_dir))
    monkeypatch.setenv('no_proxy', '*')
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    token = add_token(store.root, 'agent-client', 'agent')
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, key)
    server = make_server(str(store.root), quiet=True, require_token_for_read=True)
    requests = []
    handler_class = cast(type[Handler], server.RequestHandlerClass)
    original = handler_class.do_POST

    def record_post(handler):
        requests.append(handler.path)  # Never retain request headers or bearer values.
        return original(handler)

    monkeypatch.setattr(handler_class, 'do_POST', record_post)
    with server:
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield store, server.server_port, token, cert, requests
        finally:
            server.shutdown()
            worker.join(timeout=5)


def test_private_registry_accepts_trusted_https_and_revokes_access(tls_registry, monkeypatch):
    store, port, token, cert, _ = tls_registry
    monkeypatch.setenv('SSL_CERT_FILE', str(cert))
    url = f'https://127.0.0.1:{port}'
    client = RemoteStore(url, token)
    assert client.info()['store_id'] == store.info()['store_id']
    with pytest.raises(PermissionDenied):
        RemoteStore(url).list_skills()
    assert revoke_tokens(store.root, 'agent-client') == 1
    with pytest.raises(PermissionDenied, match='revoked'):
        client.list_skills()


@pytest.mark.parametrize('trusted', [False, True], ids=['untrusted-certificate', 'hostname-mismatch'])
def test_https_verification_failure_sends_no_registry_request(tls_registry, tmp_path, monkeypatch, trusted):
    _, port, token, cert, requests = tls_registry
    # Only the trusted case loads the registry's certificate, whose SAN names 127.0.0.1.
    if not trusted:
        unrelated = tmp_path / 'unrelated'
        unrelated.mkdir()
        cert, _ = self_signed_certificate(unrelated)
    monkeypatch.setenv('SSL_CERT_FILE', str(cert))
    host = 'localhost' if trusted else '127.0.0.1'
    with pytest.raises(SkillstoreError, match='CERTIFICATE_VERIFY_FAILED'):
        RemoteStore(f'https://{host}:{port}', token).info()
    assert requests == []


@pytest.mark.parametrize('contents', ['', 'This is not a PEM certificate.'], ids=['empty', 'malformed'])
def test_invalid_ca_bundle_fails_before_opening_https_connection(
    tls_registry, tmp_path, monkeypatch, contents
):
    _, port, token, _, requests = tls_registry
    bundle = tmp_path / 'invalid-ca.pem'
    bundle.write_text(contents)
    monkeypatch.setenv('SSL_CERT_FILE', str(bundle))

    def unexpected_connection(*_args, **_kwargs):
        pytest.fail('an invalid CA bundle must fail before opening a connection')

    monkeypatch.setattr('urllib.request.OpenerDirector.open', unexpected_connection)
    with pytest.raises(SkillstoreError) as failure:
        RemoteStore(f'https://127.0.0.1:{port}', token).info()
    assert isinstance(failure.value.__context__, ssl.SSLError)
    assert requests == []
