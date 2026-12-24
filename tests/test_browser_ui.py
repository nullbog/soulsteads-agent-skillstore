import http.client
import json
import threading
from http.server import ThreadingHTTPServer

from skillstore import server as registry
from skillstore.server import Handler
from skillstore.store import LocalStore


def test_browser_routes_and_authentication():
    class TestHandler(Handler):
        require_token_for_read = True

    with ThreadingHTTPServer(('127.0.0.1', 0), TestHandler) as server:
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        conn = http.client.HTTPConnection('127.0.0.1', server.server_port, timeout=3)
        try:
            for path, content_type in [
                ('/', 'text/html'),
                ('/ui/app.js', 'text/javascript'),
                ('/ui/app.css', 'text/css'),
                ('/ui/favicon.svg', 'image/svg+xml'),
            ]:
                conn.request('GET', path)
                response = conn.getresponse()
                assert response.status == 200
                assert response.getheader('Content-Type', '').startswith(content_type)
                assert response.getheader('Cache-Control') == 'no-store'
                assert "frame-ancestors 'none'" in response.getheader('Content-Security-Policy', '')
                body = response.read()
                assert body
                if path == '/':
                    assert b'data-section="tracked"' in body
                    assert b'data-section="tracked-review"' in body
                    assert b'rel="icon" type="image/svg+xml" href="/ui/favicon.svg"' in body
                    assert b'class="mark" src="/ui/favicon.svg" width="46" height="46" alt=""' in body
                    assert "img-src 'self'" in response.getheader('Content-Security-Policy', '')
                elif path == '/ui/favicon.svg':
                    assert body.startswith(b'<svg ')
            conn.request('GET', '/ui/unknown')
            assert conn.getresponse().status == 404
            conn.close()
            conn.request('POST', '/v1/rpc', '{"method":"list_skills","params":{}}')
            response = conn.getresponse()
            assert response.status in (401, 403)
            assert b'"result"' not in response.read()
        finally:
            conn.close()
            server.shutdown()
            worker.join()


def test_browser_sessions_keep_bearer_rpc_separate_and_recheck_authority(tmp_path, monkeypatch):
    store = LocalStore.init(tmp_path / 'registry', ['reviewer'])
    first = registry.add_token(store.root, 'reviewer')
    second = registry.add_token(store.root, 'reader')
    clock = 1000
    monkeypatch.setattr(registry, 'monotonic', lambda: clock)
    with registry.make_server(store.root, require_token_for_read=True, quiet=True) as server:
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        conn = http.client.HTTPConnection('127.0.0.1', server.server_port, timeout=3)

        def post(path, headers, method='tracked_access'):
            conn.request('POST', path, json.dumps({'method': method}), headers)
            response = conn.getresponse()
            return response.status, response.getheader('Set-Cookie'), json.loads(response.read())

        def connect(token):
            status, cookie, data = post('/v1/browser/session', {
                'Authorization': f'Bearer {token}', 'X-Skillstore-Session': 'connect',
            })
            assert status == 200
            assert {'Secure', 'HttpOnly', 'SameSite=Strict', 'Path=/v1/browser/'} <= set(cookie.split('; '))
            return {'Cookie': cookie.split('; ')[0], 'X-Skillstore-Session': data['selector']}

        rpc = '/v1/browser/rpc'
        try:
            reviewer = connect(first)
            reader = connect(second)
            assert post(rpc, reviewer)[2]['result']['review'] is True
            assert post(rpc, reader)[2]['result']['review'] is False
            assert post(rpc, {'Cookie': reviewer['Cookie']})[0] == 403
            assert post(rpc, {'X-Skillstore-Session': reviewer['X-Skillstore-Session']})[0] == 401
            assert post(rpc, dict(reader, Cookie=reviewer['Cookie']))[0] == 401
            assert post(rpc, dict(reviewer, **{'Sec-Fetch-Site': 'same-site'}))[0] == 403
            assert post('/v1/rpc', reviewer)[0] == 403
            assert post('/v1/rpc', {'Authorization': f'Bearer {first}'})[0] == 200

            assert post('/v1/browser/logout', reader)[0] == 200
            assert post(rpc, reader)[0] == 401
            assert post(rpc, reviewer)[0] == 200
            reader = connect(second)
            read = registry.Handler._read_rpc

            def read_after_revocation(handler):
                request = read(handler)
                registry.revoke_tokens(store.root, 'reader')
                return request

            with monkeypatch.context() as during_read:
                during_read.setattr(registry.Handler, '_read_rpc', read_after_revocation)
                assert post(rpc, reader)[0] == 401
            assert post(rpc, reader)[0] == 401
            assert post(rpc, reviewer)[0] == 200
            clock += registry.BROWSER_TTL
            assert post(rpc, reviewer)[0] == 401
            assert post('/v1/rpc', {'Authorization': f'Bearer {first}'})[0] == 200
        finally:
            conn.close()
            server.shutdown()
            worker.join()
