import http.client
import threading
from http.server import ThreadingHTTPServer

from skillstore.server import Handler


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
