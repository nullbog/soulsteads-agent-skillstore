from base64 import b64encode
import gzip
from hashlib import sha256
import json
import mimetypes
import os
from http.client import HTTPConnection
from pathlib import Path
import subprocess
import sys
from threading import Thread

import pytest

from skillstore import mcp_skills, package as pkg
from skillstore.errors import UsageError
from skillstore.server import add_token, revoke_tokens
from skillstore.store import LocalStore, make_actor


@pytest.fixture
def registry(tmp_path):
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    for name, version in [('example', '1.0.0'), ('example', '1.1.0'), ('draft', '1.0.0')]:
        package = pkg.pack({
            'SKILL.md': (f'---\nname: {name}\ndescription: Fixture skill.\nlicense: Apache-2.0\n---\nRead references/guide.md.\n'.encode(), False),
            'references/guide.md': (f'Guide for {version}.\n'.encode(), False),
            'assets/sample.bin': (b'\xff\x00', False),
        })
        store.submit(package, version, make_actor('author'))
    store.review('example', '1.0.0', 'approve', make_actor('reviewer'), 'Reviewed fixture')
    return store


@pytest.fixture
def http(registry, request):
    from skillstore.mcp_http import make_server

    token = add_token(registry.root, 'client', 'agent')
    with make_server(registry, 0, skills=getattr(request, 'param', False)) as server:
        assert server.server_address[0] == '127.0.0.1'
        thread = Thread(target=server.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True)
        thread.start()
        try:
            yield server.server_port, token
        finally:
            server.shutdown()
            thread.join(timeout=5)


MODERN_PROTOCOL_VERSION = '2026-07-28'


def rpc(method, params=None, **fields):
    return {'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': params or {}, **fields}


def modern_rpc(method, params=None, **fields):
    params = {**(params or {}), '_meta': {
        'io.modelcontextprotocol/protocolVersion': MODERN_PROTOCOL_VERSION,
        'io.modelcontextprotocol/clientCapabilities': {},
    }}
    return rpc(method, params, **fields)


def modern_headers(method, params=None):
    headers = {
        'MCP-Protocol-Version': MODERN_PROTOCOL_VERSION,
        'Mcp-Method': method,
    }
    if method == 'tools/call':
        headers['Mcp-Name'] = (params or {})['name']
    return headers


def request(port, token, payload=None, *, headers=None, verb='POST', path='/mcp'):
    options = {'Accept': 'application/json, text/event-stream', 'Content-Type': 'application/json'}
    if token is not None:
        options['Authorization'] = 'Bearer ' + token
    options.update(headers or {})
    body = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
    conn = HTTPConnection('127.0.0.1', port, timeout=4)
    try:
        conn.request(verb, path, body if verb == 'POST' else None, options)
        response = conn.getresponse()
        data = response.read()
        return response.status, response.headers, json.loads(data) if data else None
    finally:
        conn.close()


@pytest.mark.parametrize('http', [True], indirect=True)
def test_opt_in_skills_serve_exact_reviewed_files(http, registry):
    port, token = http
    audit = registry.audit()

    def call(method, **params):
        headers = modern_headers(method, params)
        if method == 'resources/read':
            headers['Mcp-Name'] = params['uri']
        return request(port, token, modern_rpc(method, params), headers=headers)

    discovery = call('server/discover')[2]['result']
    assert discovery['capabilities'] == {
        'tools': {}, 'resources': {}, 'extensions': {'io.modelcontextprotocol/skills': {}},
    }
    status, _, message = call('skills/list')
    assert status == 200
    listing = message['result']
    assert (listing['resultType'], listing['ttlMs'], listing['cacheScope']) == ('complete', 0, 'private')
    skill, = listing['skills']
    assert skill['uri'] == 'skill://versions/1.0.0/example/SKILL.md'
    assert skill['frontmatter'] == {'name': 'example', 'description': 'Fixture skill.', 'license': 'Apache-2.0'}
    assert call('skills/get', uri=skill['uri'])[2]['result']['skill'] == skill
    available = call('resources/list')[2]['result']['resources']
    assert {item['uri'] for item in available} == {item['uri'] for item in skill['resources']}
    root = next(item for item in available if item['uri'] == skill['uri'])
    assert (root['name'], root['mimeType']) == ('example', 'text/markdown')

    expected = pkg.unpack(registry.package('example', '1.0.0'))
    assert len(skill['resources']) == len(expected)
    for item in skill['resources']:
        prefix = skill['uri'].removesuffix('SKILL.md')
        data = expected[item['uri'].removeprefix(prefix)][0]
        assert item['size'] == len(data)
        assert item['digest'] == 'sha256:' + sha256(data).hexdigest()
        status, _, message = call('resources/read', uri=item['uri'])
        assert status == 200
        content, = message['result']['contents']
        assert content['uri'] == item['uri']
        if data == b'\xff\x00':
            assert content['blob'] == '/wA='
        else:
            assert content['text'].encode() == data
    assert registry.audit() == audit


def test_resource_media_types_ignore_platform_aac_and_srt_aliases(registry, monkeypatch):
    host_types = mimetypes.MimeTypes()
    host_types.add_type('audio/x-aac', '.aac')
    host_types.add_type('application/x-subrip', '.srt')
    host_types.add_type('text/x-fixture', '.fixture')
    monkeypatch.setattr(mimetypes, 'guess_type', host_types.guess_type)
    audio = b'\xff\xf1synthetic audio'
    captions = b'1\n00:00:00,000 --> 00:00:01,000\nFixture\n'
    compressed = gzip.compress(captions, mtime=0)
    fixtures = {
        'assets/Audio.AAC': ('audio/aac', 'blob', audio),
        'references/captions.SRT': ('text/plain', 'text', captions),
        'references/captions.srt.gz': ('text/plain', 'blob', compressed),
        'assets/.aac': ('application/octet-stream', 'blob', audio),
        'references/notes.fixture': ('text/x-fixture', 'text', b'Still uses the host fallback.\n'),
    }
    files = {
        'SKILL.md': (b'---\nname: media\ndescription: Media fixture.\n---\nInstructions.\n', False),
        **{path: (data, False) for path, (_, _, data) in fixtures.items()},
    }
    registry.submit(pkg.pack(files), '1.0.0', make_actor('author'))
    registry.review('media', '1.0.0', 'approve', make_actor('reviewer'))

    resources = mcp_skills.call(registry, 'resources/list', {})['resources']
    listed = {resource['name']: resource for resource in resources}
    for path, (mime, representation, data) in fixtures.items():
        resource = listed[path]
        assert resource['mimeType'] == mime
        uri = resource['uri']
        content, = mcp_skills.call(registry, 'resources/read', {'uri': uri})['contents']
        expected = data.decode() if representation == 'text' else b64encode(data).decode()
        assert content == {'uri': uri, 'mimeType': mime, representation: expected}


@pytest.mark.parametrize('http', [True], indirect=True)
def test_skill_frontmatter_uses_yaml_12_scalar_types(http, registry):
    port, token = http
    source = (b'---\nname: scalar-types\ndescription: YAML scalar fixture.\n'
              b'metadata: {on: yes, quoted: "off", date: 2026-01-01, pinned: "012"}\n'
              b'example: [true, false, null, 012, 0o12, 0x12, 1e2]\n'
              b'---\nFixture instructions.\n')
    registry.submit(pkg.pack({'SKILL.md': (source, False)}), '1.0.0', make_actor('author'))
    registry.review('scalar-types', '1.0.0', 'approve', make_actor('reviewer'), 'Reviewed fixture')

    def call(method, **params):
        headers = modern_headers(method, params)
        if method == 'resources/read':
            headers['Mcp-Name'] = params['uri']
        status, _, message = request(port, token, modern_rpc(method, params), headers=headers)
        assert status == 200
        assert 'result' in message, message.get('error')
        return message['result']

    uri = 'skill://versions/1.0.0/scalar-types/SKILL.md'
    direct = call('skills/get', uri=uri)['skill']
    listed = next(skill for skill in call('skills/list')['skills'] if skill['uri'] == uri)
    assert direct == listed
    contents, = call('resources/read', uri=uri)['contents']
    assert contents['text'].encode() == source
    assert direct['frontmatter']['metadata'] == {'on': 'yes', 'quoted': 'off',
                                                  'date': '2026-01-01', 'pinned': '012'}
    values = direct['frontmatter']['example']
    assert values == [True, False, None, 12, 10, 18, 100.0]
    assert [type(value) for value in values] == [bool, bool, type(None), int, int, int, float]


def test_cli_exposes_a_dedicated_listener_command():
    from skillstore.cli import parser

    args = parser().parse_args(['--store', '/registry', 'serve-mcp', '--port', '9876'])
    assert (args.command, args.port) == ('serve-mcp', 9876)
    assert not args.skills
    assert parser().parse_args(['serve-mcp', '--skills']).skills


@pytest.mark.parametrize('http', [True], indirect=True)
def test_skill_resources_enforce_review_and_per_request_access(http, registry):
    port, token = http
    uri = 'skill://versions/1.0.0/example/references/guide.md'

    def read(uri, bearer=token, header=None):
        method = 'resources/read'
        headers = {**modern_headers(method), 'Mcp-Name': uri if header is None else header}
        return request(port, bearer, modern_rpc(method, {'uri': uri}), headers=headers)

    assert 'contents' in read(uri)[2]['result']
    assert read(uri, None)[0] == 401
    assert read(uri, header='skill://other/SKILL.md')[2]['error']['code'] == -32020
    for blocked in (
        'skill://versions/1.1.0/example/references/guide.md',
        'skill://versions/1.0.0/draft/SKILL.md',
        'skill://versions/1.0.0/example/%2e%2e/SKILL.md',
        'skill://versions/1.0.0/example/references%2Fguide.md',
        'file:///not-a-skill.md',
    ):
        assert read(blocked)[2]['error']['code'] == -32602
    registry.withdraw('example', '1.0.0', make_actor('reviewer'), 'Withdraw the fixture')
    assert read(uri)[2]['error']['code'] == -32602
    assert revoke_tokens(registry.root, 'client') == 1
    assert read(uri)[0] == 401


@pytest.mark.parametrize('http', [True], indirect=True)
def test_skill_manifest_and_resource_remain_version_bound(http, registry):
    port, token = http
    old_uri = 'skill://versions/1.0.0/example/SKILL.md'

    def call(method, **params):
        headers = modern_headers(method, params)
        if method == 'resources/read':
            headers['Mcp-Name'] = params['uri']
        return request(port, token, modern_rpc(method, params), headers=headers)[2]

    old = call('skills/get', uri=old_uri)['result']['skill']
    registry.review('example', '1.1.0', 'approve', make_actor('reviewer'), 'Second release')
    latest, = call('skills/list')['result']['skills']
    assert latest['uri'] == 'skill://versions/1.1.0/example/SKILL.md'
    assert call('skills/get', uri=old_uri)['result']['skill'] == old
    guide = old_uri.replace('SKILL.md', 'references/guide.md')
    assert call('resources/read', uri=guide)['result']['contents'][0]['text'] == 'Guide for 1.0.0.\n'
    expected = {item['uri'] for entry in (old, latest) for item in entry['resources']}
    for minor in range(2, 5):
        version = f'1.{minor}.0'
        registry.submit(registry.package('example', '1.1.0'), version, make_actor('author'))
        registry.review('example', version, 'approve', make_actor('reviewer'), 'Reviewed fixture')
        expected.update(uri.replace('/1.1.0/', f'/{version}/') for uri in {i['uri'] for i in latest['resources']})
    first = call('resources/list')['result']
    assert len(first['resources']) == 12
    second = call('resources/list', cursor=first['nextCursor'])['result']
    assert 'nextCursor' not in second
    first_uris = {item['uri'] for item in first['resources']}
    second_uris = {item['uri'] for item in second['resources']}
    assert not first_uris & second_uris
    assert first_uris | second_uris == expected
    assert call('resources/list', cursor='invalid')['error']['code'] == -32602
    registry.withdraw('example', '1.4.0', make_actor('reviewer'), 'Withdraw fixture')
    after_withdrawal = call('resources/list')['result']
    assert 'nextCursor' not in after_withdrawal
    assert {i['uri'] for i in after_withdrawal['resources']} == {u for u in expected if '/1.4.0/' not in u}
    path = registry.root / 'skills/example/versions/1.0.0/package/references/guide.md'
    path.write_bytes(b'Not the reviewed bytes.\n')
    assert call('resources/read', uri=guide)['error']['code'] == -32603


@pytest.mark.parametrize('http', [True], indirect=True)
@pytest.mark.parametrize('operation', ['skills/get', 'resources/read', 'inspect', 'cursor'])
def test_recorded_legacy_version_remains_readable_over_mcp(http, registry, monkeypatch, operation):
    port, token = http
    version = '1.0.1\u0662'
    author, reviewer = make_actor('author'), make_actor('reviewer')
    bundle = registry.package('example', '1.0.0')
    with pytest.raises(UsageError, match='invalid version'):
        registry.submit(bundle, version, author)
    # Recreate a release admitted under the pre-ASCII publication policy.
    parse_version = pkg.parse_version
    with monkeypatch.context() as legacy:
        legacy.setattr(pkg, 'parse_version', lambda value, **_: parse_version(value, recorded=True))
        registry.submit(bundle, version, author)
    reviewed = registry.review('example', version, 'approve', reviewer)

    def call(method, **params):
        headers = modern_headers(method, params)
        if method == 'resources/read':
            headers['Mcp-Name'] = '=?base64?' + b64encode(params['uri'].encode()).decode() + '?='
        status, _, response = request(port, token, modern_rpc(method, params), headers=headers)
        assert status == 200
        assert 'result' in response and not response['result'].get('isError'), response
        return response['result']

    skill, = call('skills/list')['skills']
    uri = skill['uri']
    assert uri == f'skill://versions/{version}/example/SKILL.md'
    if operation == 'skills/get':
        assert call('skills/get', uri=uri)['skill'] == skill
    elif operation == 'resources/read':
        content, = call('resources/read', uri=uri)['contents']
        assert content['uri'] == uri
        assert content['text'].encode() == pkg.unpack(bundle)['SKILL.md'][0]
    elif operation == 'inspect':
        registry.submit(bundle, '2.0.0', author)
        registry.review('example', '2.0.0', 'approve', reviewer)
        latest = call('tools/call', name='skillstore_inspect', arguments={'name': 'example'})
        assert json.loads(latest['content'][0]['text'])['version'] == '2.0.0'
        result = call('tools/call', name='skillstore_inspect', arguments={'name': 'example', 'version': version})
        assert json.loads(result['content'][0]['text']) == reviewed
    else:
        for other in ('0.1.0', '0.2.0', '2.0.0'):
            registry.submit(bundle, other, author)
            registry.review('example', other, 'approve', reviewer)
        first = call('resources/list')
        assert first['nextCursor'] == f'example@{version}'
        assert uri in {item['uri'] for item in first['resources']}
        second = call('resources/list', cursor=first['nextCursor'])
        assert 'nextCursor' not in second
        assert [item['uri'] for item in second['resources'] if item['name'] == 'example'] == [
            'skill://versions/2.0.0/example/SKILL.md',
        ]


def test_skills_unsupported_when_opt_in_is_absent(http):
    port, token = http
    method = 'skills/list'
    status, _, message = request(port, token, modern_rpc(method), headers=modern_headers(method))
    assert status == 404 and message['error']['code'] == -32601


def test_stateless_handshake_and_reviewed_only_catalog(http, registry):
    port, token = http
    audit = registry.audit()
    for version in ['2025-03-26', '2025-06-18', '2025-11-25', 'future']:
        status, headers, msg = request(port, token, rpc('initialize', {'protocolVersion': version}))
        assert status == 200 and headers['Content-Type'] == 'application/json'
        assert 'MCP-Session-Id' not in headers
        assert msg['result']['protocolVersion'] == (version if version != 'future' else '2025-11-25')
        assert msg['result']['capabilities'] == {'tools': {}}
    status, _, msg = request(port, token, {'jsonrpc': '2.0', 'method': 'notifications/initialized'})
    assert (status, msg) == (202, None)
    assert request(port, token, verb='GET')[0] == 405
    assert request(port, token, verb='DELETE')[0] == 405
    assert request(port, token, rpc('ping'))[2]['result'] == {}
    tools = request(port, token, rpc('tools/list'))[2]['result']['tools']
    assert {t['name'] for t in tools} == {'skillstore_search', 'skillstore_inspect'}
    assert all(t['annotations']['readOnlyHint'] for t in tools)

    def call(operation, **arguments):
        return request(port, token, rpc('tools/call', {'name': 'skillstore_' + operation, 'arguments': arguments}))[2]['result']

    found = json.loads(call('search')['content'][0]['text'])
    assert [r['name'] for r in found] == ['example']
    for args in ({'name': 'example'}, {'name': 'example', 'version': '1.0.0'}):
        assert json.loads(call('inspect', **args)['content'][0]['text']) == registry.release('example', '1.0.0')
    pending = call('inspect', name='example', version='1.1.0')
    assert pending == call('inspect', name='draft') == call('inspect', name='missing')
    assert pending['isError'] and 'draft' not in pending['content'][0]['text']
    for name in ['tracking_list', 'backup_hermes', 'install', 'submit', 'review', 'status']:
        assert call(name)['isError']
    assert call('search', include_unreviewed='true')['isError']
    assert registry.audit() == audit
    registry.withdraw('example', '1.0.0', make_actor('reviewer'), 'Withdraw the fixture')
    assert call('inspect', name='example', version='1.0.0') == pending


def test_modern_discovery_and_catalog_results_include_protocol_metadata(http):
    port, token = http

    discover = modern_rpc('server/discover')
    status, headers, message = request(port, token, discover, headers=modern_headers('server/discover'))
    assert status == 200 and headers['Content-Type'] == 'application/json'
    result = message['result']
    assert result['resultType'] == 'complete'
    assert result['supportedVersions'][0] == MODERN_PROTOCOL_VERSION
    assert result['capabilities'] == {'tools': {}}
    assert result['ttlMs'] >= 0 and result['cacheScope'] == 'private'
    assert result['_meta']['io.modelcontextprotocol/serverInfo']['name'] == 'skillstore'

    listing = modern_rpc('tools/list')
    status, _, message = request(port, token, listing, headers=modern_headers('tools/list'))
    assert status == 200
    result = message['result']
    assert result['resultType'] == 'complete'
    assert result['ttlMs'] >= 0 and result['cacheScope'] == 'private'
    assert {tool['name'] for tool in result['tools']} == {'skillstore_search', 'skillstore_inspect'}

    params = {'name': 'skillstore_search', 'arguments': {}}
    call = modern_rpc('tools/call', params)
    status, _, message = request(port, token, call, headers=modern_headers('tools/call', params))
    assert status == 200
    result = message['result']
    assert result['resultType'] == 'complete'
    assert result['_meta']['io.modelcontextprotocol/serverInfo']['version'] == '0.3.0'
    assert [item['name'] for item in json.loads(result['content'][0]['text'])] == ['example']


def test_modern_header_validation_errors_and_token_revocation(http, registry):
    port, token = http
    payload = modern_rpc('tools/list')
    headers = modern_headers('tools/list')

    status, _, message = request(port, token, payload, headers={k: v for k, v in headers.items() if k != 'Mcp-Method'})
    assert status == 400 and message['error']['code'] == -32020
    status, _, message = request(port, token, payload, headers={**headers, 'Mcp-Method': 'ping'})
    assert status == 400 and message['error']['code'] == -32020
    status, _, message = request(port, token, payload, headers={
        **headers, 'Mcp-Method': '=?base64?dG9vbHMvbGlzdA==?=',
    })
    assert status == 400 and message['error']['code'] == -32020

    params = {'name': 'skillstore_search', 'arguments': {}}
    status, _, message = request(port, token, modern_rpc('tools/call', params),
                                  headers={'MCP-Protocol-Version': MODERN_PROTOCOL_VERSION, 'Mcp-Method': 'tools/call'})
    assert status == 400 and message['error']['code'] == -32020
    encoded_headers = {**modern_headers('tools/call', params), 'Mcp-Name': '=?base64?c2tpbGxzdG9yZV9zZWFyY2g=?='}
    status, _, message = request(port, token, modern_rpc('tools/call', params), headers=encoded_headers)
    assert status == 200 and message['result']['resultType'] == 'complete'
    mismatched_meta = modern_rpc('tools/list')
    mismatched_meta['params']['_meta']['io.modelcontextprotocol/protocolVersion'] = '2025-11-25'
    status, _, message = request(port, token, mismatched_meta, headers=headers)
    assert status == 400 and message['error']['code'] == -32020

    unsupported = rpc('tools/list', {'_meta': {
        'io.modelcontextprotocol/protocolVersion': '2099-01-01',
        'io.modelcontextprotocol/clientCapabilities': {},
    }})
    status, _, message = request(port, token, unsupported, headers={
        'MCP-Protocol-Version': '2099-01-01', 'Mcp-Method': 'tools/list',
    })
    assert status == 400
    assert message['error'] == {
        'code': -32022,
        'message': 'Unsupported protocol version',
        'data': {'supported': [MODERN_PROTOCOL_VERSION, '2025-11-25', '2025-06-18', '2025-03-26'], 'requested': '2099-01-01'},
    }
    status, _, message = request(port, token, modern_rpc('unknown'), headers=modern_headers('unknown'))
    assert status == 404 and message['error']['code'] == -32601

    assert request(port, None, payload, headers=headers)[0] == 401
    assert revoke_tokens(registry.root, 'client') == 1
    assert request(port, token, payload, headers=headers)[0] == 401


def test_network_transport_admission(http, registry):
    port, token = http
    payload = rpc('tools/list')
    for verb in ['GET', 'POST', 'DELETE']:
        assert request(port, token, payload, verb=verb, headers={'Origin': 'https://untrusted.example'})[0] == 403
        status, headers, _ = request(port, None, payload, verb=verb)
        assert status == 401 and headers['WWW-Authenticate'] == 'Bearer'
    assert request(port, token, payload, headers={'Host': 'invalid.example'})[0] == 403
    assert request(port, token, payload, headers={'MCP-Protocol-Version': 'invalid'})[0] == 400
    assert request(port, token, payload, headers={'Content-Type': 'text/plain'})[0] == 415
    assert request(port, token, payload, headers={'Accept': 'text/event-stream'})[0] == 406
    assert request(port, token, {'method': 'list_skills'}, path='/v1/rpc')[0] == 404
    assert request(port, token, b'{' + b' ' * (64 * 1024))[0] == 413
    assert request(port, token, b'{')[2]['error']['code'] == -32700
    assert request(port, token, [payload])[2]['error']['code'] == -32600
    assert request(port, token, rpc('unknown'))[2]['error']['code'] == -32601
    assert request(port, token, rpc('tools/call', ['invalid']))[2]['error']['code'] == -32602
    assert revoke_tokens(registry.root, 'client') == 1
    assert request(port, token, payload)[0] == 401


def test_remote_registry_cannot_be_used_as_listener_backend(tmp_path):
    result = subprocess.run([sys.executable, '-B', '-m', 'skillstore', '--store', 'https://example.org', 'serve-mcp'],
                            cwd=tmp_path, env={**os.environ, 'PYTHONPATH': str(Path(__file__).resolve().parents[1] / 'src')},
                            capture_output=True, text=True, timeout=5)
    assert result.returncode != 0 and not result.stdout
    assert json.loads(result.stderr)['error'] == 'usage_error'
