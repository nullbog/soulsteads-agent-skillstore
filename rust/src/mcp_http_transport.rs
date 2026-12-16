//! Dedicated loopback listener for Skillstore's authenticated Streamable HTTP MCP.
//!
//! HTTP framing, connection limits, and per-request auth are here. Policy,
//! JSON-RPC admission, method handling, and all store access are elsewhere.

use crate::mcp_http_rpc::{self as rpc, Admission, CallError, HttpReply};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
    Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Map, Value};
use std::{
    convert::Infallible,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, sync::Semaphore};

const MAX_CONNECTIONS: usize = 8;
const HEADER_BYTES: usize = 16 * 1024;
const HEADERS: usize = 40;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(45);

pub type Authorizer = dyn Fn(&str) -> bool + Send + Sync;
pub type Dispatcher = dyn Fn(&str, &Map<String, Value>) -> Result<Value, CallError> + Send + Sync;

#[derive(Clone)]
struct Callbacks {
    authorize: Arc<Authorizer>,
    catalog: Arc<Dispatcher>,
    skills: Option<Arc<Dispatcher>>,
    version: Arc<str>,
    jobs: Arc<Semaphore>,
}

pub struct McpHttpServer {
    listener: TcpListener,
    version: Arc<str>,
}

impl McpHttpServer {
    pub async fn bind(port: u16, version: String) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        Ok(Self {
            listener,
            version: version.into(),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn serve(
        self,
        authorize: Arc<Authorizer>,
        catalog: Arc<Dispatcher>,
        skills: Option<Arc<Dispatcher>>,
    ) -> io::Result<()> {
        let port = self.local_addr()?.port();
        let callbacks = Callbacks {
            authorize,
            catalog,
            skills,
            version: self.version,
            jobs: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        };
        let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let connection = connections
                .clone()
                .acquire_owned()
                .await
                .expect("server owns connection semaphore");
            let (stream, peer) = self.listener.accept().await?;
            if !peer.ip().is_loopback() {
                continue;
            }
            let callbacks = callbacks.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| handle(req, port, callbacks.clone()));
                let mut builder = http1::Builder::new();
                builder
                    .keep_alive(false)
                    .max_headers(HEADERS)
                    .max_buf_size(HEADER_BYTES)
                    .timer(TokioTimer::new())
                    .header_read_timeout(READ_TIMEOUT);
                let _ = tokio::time::timeout(
                    CONNECTION_TIMEOUT,
                    builder.serve_connection(TokioIo::new(stream), service),
                )
                .await;
                drop(connection);
            });
        }
    }
}

type ResponseBody = Response<Full<Bytes>>;

fn empty(status: u16) -> ResponseBody {
    encode(HttpReply {
        status,
        headers: vec![("Cache-Control", "no-store"), ("Content-Length", "0")],
        body: None,
    })
}

fn encode(reply: HttpReply) -> ResponseBody {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = Response::builder().status(status);
    for (key, value) in reply.headers {
        response = response.header(key, value);
    }
    let body = reply
        .body
        .as_ref()
        .map(|data| Bytes::from(serde_json::to_vec(data).expect("JSON Value is serializable")))
        .unwrap_or_default();
    response
        .body(Full::new(body))
        .expect("constant MCP response headers are valid")
}

fn bearer(headers: &[(&str, &str)]) -> Option<String> {
    let mut found = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("Authorization"));
    let token = found.next()?.1.strip_prefix("Bearer ")?.trim();
    if found.next().is_some() || token.is_empty() {
        return None;
    }
    Some(token.to_owned())
}

async fn handle(
    request: Request<Incoming>,
    port: u16,
    callbacks: Callbacks,
) -> Result<ResponseBody, Infallible> {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path_and_query().map_or("", |uri| uri.as_str());
    let method = parts.method.as_str();
    // Latin-1 matches Python's transport header representation. In
    // particular, never discard a non-ASCII or duplicate header.
    let headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.as_bytes().iter().copied().map(char::from).collect(),
            )
        })
        .collect();
    let borrowed: Vec<(&str, &str)> = headers
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();

    // Run admission with no auth first. Malformed Host/Origin or a wrong
    // path must never reach the auth provider, let alone dispatch.
    let challenge = match rpc::admit(method, path, &borrowed, port, false) {
        Admission::Reply(reply) if reply.status == 401 => reply,
        Admission::Reply(reply) => return Ok(encode(reply)),
        Admission::ReadBody(_) => return Ok(empty(500)),
    };
    let Some(token) = bearer(&borrowed) else {
        return Ok(encode(challenge));
    };
    let verify = callbacks.authorize.clone();
    let slot = callbacks
        .jobs
        .clone()
        .acquire_owned()
        .await
        .expect("server owns work semaphore");
    let authorized = match tokio::task::spawn_blocking(move || {
        let _slot = slot;
        verify(&token)
    })
    .await
    {
        Ok(value) => value,
        Err(_) => return Ok(empty(500)),
    };
    if !authorized {
        return Ok(encode(challenge));
    }
    let length = match rpc::admit(method, path, &borrowed, port, true) {
        Admission::ReadBody(length) => length,
        Admission::Reply(reply) => return Ok(encode(reply)),
    };
    let bytes =
        match tokio::time::timeout(READ_TIMEOUT, Limited::new(body, rpc::MAX_BODY).collect()).await
        {
            Ok(Ok(body)) => body.to_bytes(),
            Ok(Err(_)) => return Ok(empty(400)),
            Err(_) => return Ok(empty(408)),
        };
    if bytes.len() != length {
        return Ok(empty(400));
    }
    let slot = callbacks
        .jobs
        .clone()
        .acquire_owned()
        .await
        .expect("server owns work semaphore");
    let result = tokio::task::spawn_blocking(move || {
        // If a socket deadline expires, the task still holds the bounded
        // work slot until the embedding callback actually returns.
        let _slot = slot;
        let headers: Vec<(&str, &str)> = headers
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let catalog: rpc::Callback<'_> = &*callbacks.catalog;
        let skills = callbacks
            .skills
            .as_deref()
            .map(|handler| -> rpc::Callback<'_> { handler });
        rpc::process(&headers, &bytes, &callbacks.version, catalog, skills)
    })
    .await;
    Ok(match result {
        Ok(reply) => encode(reply),
        Err(_) => empty(500),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        runtime::Builder,
    };

    async fn request(
        address: SocketAddr,
        host: &str,
        extras: &str,
        body: &str,
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(format!("POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extras}\r\n{body}", body.len()).as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        (
            head.split_whitespace().nth(1).unwrap().parse().unwrap(),
            head.to_ascii_lowercase(),
            body.into(),
        )
    }

    #[test]
    fn loopback_authenticated_admission_and_rpc() {
        Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let server = McpHttpServer::bind(0, "0.2.0".into()).await.unwrap();
            let addr = server.local_addr().unwrap();
            assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
            let host = format!("localhost:{}", addr.port());
            let checked = Arc::new(AtomicUsize::new(0));
            let dispatched = Arc::new(AtomicUsize::new(0));
            let checked_for_auth = checked.clone();
            let dispatched_for_rpc = dispatched.clone();
            let task = tokio::spawn(server.serve(
                Arc::new(move |token| {
                    checked_for_auth.fetch_add(1, Ordering::SeqCst);
                    token == "local-fixture"
                }),
                Arc::new(move |method, _| {
                    assert_eq!(method, "skillstore_search");
                    dispatched_for_rpc.fetch_add(1, Ordering::SeqCst);
                    Ok(serde_json::json!([]))
                }),
                None,
            ));
            let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"skillstore_search"}}"#;
            let good = "Authorization: Bearer local-fixture\r\n";
            assert_eq!(request(addr, "not-local.invalid", good, body).await.0, 403);
            assert_eq!(request(addr, &host, &format!("{good}Origin: http://localhost\r\n"), body).await.0, 403);
            let missing = request(addr, &host, "", body).await;
            assert_eq!(missing.0, 401);
            assert!(missing.1.contains("www-authenticate: bearer"));
            assert!(missing.2.is_empty());
            assert_eq!(request(addr, &host, &format!("{good}{good}"), body).await.0, 401);
            assert_eq!(checked.load(Ordering::SeqCst), 0);
            assert_eq!(request(addr, &host, "Authorization: Bearer wrong\r\n", body).await.0, 401);
            assert_eq!(dispatched.load(Ordering::SeqCst), 0);
            let accepted = request(addr, &host, good, body).await;
            assert_eq!(accepted.0, 200);
            assert!(accepted.1.contains("cache-control: no-store"));
            let output: Value = serde_json::from_str(&accepted.2).unwrap();
            assert_eq!(output["result"]["content"][0]["text"], "[]");
            assert_eq!(dispatched.load(Ordering::SeqCst), 1);
            task.abort();
        });
    }
}
