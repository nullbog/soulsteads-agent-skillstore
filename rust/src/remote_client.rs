//! Native Skillstore registry JSON RPC client; never forward a bearer to redirects.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::{
    blocking::{Client, ClientBuilder, Response},
    header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    redirect::Policy,
    Certificate, Url,
};
use serde_json::{json, Map, Value};
use std::{
    env, fmt, fs,
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    time::Duration,
};

const MAX_RPC_BYTES: usize = 40 * 1024 * 1024;
const MAX_CA_BUNDLE_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Structured error codes and details match the Python store error envelope.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteError {
    pub code: String,
    pub message: String,
    pub details: Map<String, Value>,
    pub(crate) http_status: Option<u16>,
    pub(crate) uncertain_delivery: bool,
}

impl RemoteError {
    fn failure(message: impl Into<String>) -> Self {
        Self {
            code: "error".into(),
            message: message.into(),
            details: Map::new(),
            http_status: None,
            uncertain_delivery: false,
        }
    }

    pub fn to_payload(&self) -> Value {
        let mut result = self.details.clone();
        result.insert("ok".into(), Value::Bool(false));
        result.insert("error".into(), Value::String(self.code.clone()));
        result.insert("message".into(), Value::String(self.message.clone()));
        Value::Object(result)
    }
}
impl fmt::Display for RemoteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}
impl std::error::Error for RemoteError {}

pub struct RemoteClient {
    location: String,
    rpc_url: Url,
    http: Client,
    authorization: Option<HeaderValue>,
    token: Option<String>,
}

impl RemoteClient {
    pub fn new(url: &str, token: Option<&str>) -> Result<Self, RemoteError> {
        Self::with_timeout(url, token, DEFAULT_TIMEOUT)
    }

    pub fn with_timeout(
        url: &str,
        token: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, RemoteError> {
        Self::build(url, token, timeout, false)
    }

    pub(crate) fn without_retries(
        url: &str,
        token: &str,
        timeout: Duration,
    ) -> Result<Self, RemoteError> {
        Self::build(url, Some(token), timeout, true)
    }

    fn build(
        url: &str,
        token: Option<&str>,
        timeout: Duration,
        no_retry: bool,
    ) -> Result<Self, RemoteError> {
        let location = url.trim_end_matches('/');
        let (_, rest) = location
            .split_once("://")
            .ok_or_else(|| RemoteError::failure("registry URL must use http or https"))?;
        let authority = rest.split('/').next().unwrap_or("");
        if authority.contains('@') || location.contains(['?', '#']) {
            return Err(RemoteError::failure(
                "registry URLs must not contain credentials, queries or fragments",
            ));
        }
        if location
            .chars()
            .any(|ch| ch == '\\' || ch.is_ascii_control() || ch.is_whitespace())
        {
            return Err(RemoteError::failure("invalid registry URL"));
        }
        let url = Url::parse(location)
            .map_err(|_| RemoteError::failure("registry URL must use http or https"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(RemoteError::failure("registry URL must use http or https"));
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(RemoteError::failure(
                "registry URLs must not contain credentials, queries or fragments",
            ));
        }
        let raw_host = host_before_normalization(authority);
        let localhost = raw_host.eq_ignore_ascii_case("localhost");
        let loopback = localhost
            || raw_host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        let token = token.filter(|token| !token.is_empty());
        let authenticated_http = token.is_some() && url.scheme() == "http";
        if authenticated_http && !loopback {
            return Err(RemoteError::failure(
                "authenticated non-loopback registries require HTTPS",
            ));
        }
        if timeout.is_zero() {
            return Err(RemoteError::failure("registry timeout must be positive"));
        }

        // Besides disabling redirects, ignore environment proxies: a plain HTTP
        // loopback authorization header must only be delivered to the local socket.
        let mut client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(timeout)
            .timeout(timeout);
        if no_retry {
            client = client.retry(reqwest::retry::never());
        }
        if url.scheme() == "https" {
            if let Some(path) = env::var_os("SSL_CERT_FILE").filter(|path| !path.is_empty()) {
                client = registry_ca_bundle(client, Path::new(&path))?;
            }
        }
        if authenticated_http && localhost {
            let port = url.port_or_known_default().unwrap_or(80);
            client = client.resolve_to_addrs(
                "localhost",
                &[
                    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
                    SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port),
                ],
            );
        }
        let http = client
            .build()
            .map_err(|_| RemoteError::failure("cannot initialize registry client"))?;
        let authorization = token
            .map(|token| {
                let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| RemoteError::failure("invalid registry token"))?;
                header.set_sensitive(true);
                Ok::<_, RemoteError>(header)
            })
            .transpose()?;
        let rpc_url = Url::parse(&format!("{location}/v1/rpc"))
            .map_err(|_| RemoteError::failure("invalid registry RPC URL"))?;
        Ok(Self {
            location: location.to_owned(),
            rpc_url,
            http,
            authorization,
            token: token.map(str::to_owned),
        })
    }

    /// The normalized spelling supplied by the caller, with trailing slashes removed.
    pub fn location(&self) -> &str {
        &self.location
    }

    /// JSON object parameters only; null values and local actor hints are never sent.
    pub fn call(&self, method: &str, params: Value) -> Result<Value, RemoteError> {
        self.call_with_response_limit(method, params, MAX_RPC_BYTES)
    }

    pub(crate) fn call_with_response_limit(
        &self,
        method: &str,
        params: Value,
        response_limit: usize,
    ) -> Result<Value, RemoteError> {
        self.call_bounded(method, params, response_limit, None)
    }

    pub(crate) fn call_bounded(
        &self,
        method: &str,
        params: Value,
        response_limit: usize,
        deadline: Option<std::time::Instant>,
    ) -> Result<Value, RemoteError> {
        let Value::Object(mut params) = params else {
            return Err(RemoteError::failure(
                "registry RPC parameters must be an object",
            ));
        };
        params.retain(|key, value| key != "actor" && !value.is_null());
        let request = serde_json::to_vec(&json!({"method":method,"params":params}))
            .map_err(|_| RemoteError::failure("cannot encode registry request"))?;
        if request.len() > MAX_RPC_BYTES {
            return Err(RemoteError::failure("registry request exceeds size limit"));
        }
        let mut request = self
            .http
            .post(self.rpc_url.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(request);
        if let Some(header) = &self.authorization {
            request = request.header(AUTHORIZATION, header.clone());
        }
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(RemoteError::failure("registry deadline expired"));
            }
            request = request.timeout(remaining);
        }
        let response = request.send().map_err(transport_error)?;
        self.decode(response, response_limit, deadline.is_some())
    }

    pub fn package(&self, name: &str, version: &str) -> Result<Vec<u8>, RemoteError> {
        let package = self.call("package", json!({"name":name,"version":version}))?;
        let encoded = package
            .get("package_b64")
            .and_then(Value::as_str)
            .ok_or_else(|| RemoteError::failure("registry returned no package data"))?;
        STANDARD
            .decode(encoded)
            .map_err(|_| RemoteError::failure("registry returned invalid base64 package data"))
    }

    fn decode(&self, response: Response, limit: usize, strict: bool) -> Result<Value, RemoteError> {
        let status = response.status();
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(RemoteError::failure("registry response exceeds size limit"));
        }
        let mut body = Vec::new();
        response
            .take(limit as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|error| {
                let mut failure = if error.kind() == std::io::ErrorKind::TimedOut {
                    RemoteError::failure("registry request timed out")
                } else {
                    RemoteError::failure("could not read registry response")
                };
                failure.uncertain_delivery = true;
                failure
            })?;
        if body.len() > limit {
            return Err(RemoteError::failure("registry response exceeds size limit"));
        }
        let decoded = if strict {
            serde_json::from_slice::<StrictValue>(&body).map(|value| value.0)
        } else {
            serde_json::from_slice::<Value>(&body)
        };
        let mut payload = match decoded {
            Ok(Value::Object(payload)) => payload,
            _ if !status.is_success() => {
                return Err(RemoteError::failure(format!(
                    "store returned HTTP {}",
                    status.as_u16()
                )));
            }
            _ => return Err(RemoteError::failure("registry returned invalid JSON")),
        };
        let ok = payload.get("ok").and_then(Value::as_bool);
        if ok == Some(true) {
            if strict && status.as_u16() != 200 {
                return Err(RemoteError::failure("invalid registry success status"));
            }
            let result = payload
                .remove("result")
                .ok_or_else(|| RemoteError::failure("registry returned no result"))?;
            if self
                .token
                .as_deref()
                .is_some_and(|token| contains_token(&result, token))
            {
                return Err(RemoteError::failure(
                    "registry returned credential material",
                ));
            }
            return Ok(result);
        }
        let code = payload
            .remove("error")
            .and_then(|value| {
                value.as_str().and_then(|s| {
                    matches!(
                        s,
                        "error"
                            | "validation_failed"
                            | "conflict"
                            | "integrity_error"
                            | "not_reviewed"
                            | "permission_denied"
                            | "not_found"
                            | "usage_error"
                    )
                    .then(|| s.to_string())
                })
            })
            .unwrap_or_else(|| "error".into());
        let message = payload
            .remove("message")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "store error".into());
        payload.remove("ok");
        let mut error = RemoteError {
            code,
            message,
            details: payload,
            http_status: (ok == Some(false)).then(|| status.as_u16()),
            uncertain_delivery: false,
        };
        if let Some(token) = self.token.as_deref() {
            error.message = error.message.replace(token, "[redacted]");
            let mut details = Value::Object(std::mem::take(&mut error.details));
            redact_token(&mut details, token);
            if let Value::Object(details) = details {
                error.details = details;
            }
        }
        Err(error)
    }
}

/// Preserve JSON types while rejecting ambiguous duplicate keys in machine
/// connector receipts. The ordinary interactive client retains its parser.
struct StrictValue(Value);

impl<'de> serde::Deserialize<'de> for StrictValue {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, SeqAccess, Visitor};

        struct Strict;
        impl<'de> Visitor<'de> for Strict {
            type Value = Value;
            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("JSON with distinct object keys")
            }
            fn visit_bool<E: Error>(self, value: bool) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_i64<E: Error>(self, value: i64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_u64<E: Error>(self, value: u64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_f64<E: Error>(self, value: f64) -> Result<Value, E> {
                serde_json::Number::from_f64(value)
                    .map(Value::Number)
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }
            fn visit_str<E: Error>(self, value: &str) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_unit<E: Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
                let mut values = Vec::new();
                while let Some(StrictValue(value)) = items.next_element()? {
                    values.push(value);
                }
                Ok(Value::Array(values))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
                let mut values = Map::new();
                while let Some((name, StrictValue(value))) =
                    items.next_entry::<String, StrictValue>()?
                {
                    if values.insert(name, value).is_some() {
                        return Err(A::Error::custom("duplicate JSON field"));
                    }
                }
                Ok(Value::Object(values))
            }
        }
        decoder.deserialize_any(Strict).map(Self)
    }
}

fn registry_ca_bundle(client: ClientBuilder, path: &Path) -> Result<ClientBuilder, RemoteError> {
    let fail = || {
        RemoteError::failure(
            "SSL_CERT_FILE must identify a readable absolute PEM CA bundle for registry HTTPS",
        )
    };
    if !path.is_absolute() || !fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(fail());
    }
    let mut pem = Vec::new();
    fs::File::open(path)
        .map_err(|_| fail())?
        .take(MAX_CA_BUNDLE_BYTES + 1)
        .read_to_end(&mut pem)
        .map_err(|_| fail())?;
    if pem.len() as u64 > MAX_CA_BUNDLE_BYTES {
        return Err(fail());
    }
    let certificates = Certificate::from_pem_bundle(&pem).map_err(|_| fail())?;
    if certificates.is_empty() {
        return Err(fail());
    }
    // An explicitly selected bundle supplies the trust roots for this client.
    let client = client.tls_built_in_root_certs(false);
    Ok(certificates
        .into_iter()
        .fold(client, ClientBuilder::add_root_certificate))
}

/// Encode an immutable package for submit/propose RPC arguments.
pub fn encode_package(package: &[u8]) -> String {
    STANDARD.encode(package)
}

fn host_before_normalization(authority: &str) -> &str {
    // Check the input spelling before URL normalization can turn 127.1 or a hex
    // spelling into a loopback IPv4 literal; Python does not treat them as local.
    if let Some(bracketed) = authority.strip_prefix('[') {
        return bracketed
            .split_once(']')
            .map(|(host, _)| host)
            .unwrap_or("");
    }
    authority.split(':').next().unwrap_or("")
}

fn transport_error(error: reqwest::Error) -> RemoteError {
    let mut failure = if error.is_timeout() {
        RemoteError::failure("registry request timed out")
    } else {
        // reqwest error Display may include a URL. Never emit it or request headers.
        RemoteError::failure("cannot reach registry")
    };
    failure.uncertain_delivery = true;
    failure
}

fn contains_token(value: &Value, token: &str) -> bool {
    match value {
        Value::String(value) => value.contains(token),
        Value::Array(items) => items.iter().any(|item| contains_token(item, token)),
        Value::Object(items) => items
            .iter()
            .any(|(key, value)| key.contains(token) || contains_token(value, token)),
        _ => false,
    }
}

fn redact_token(value: &mut Value, token: &str) {
    match value {
        Value::String(value) => *value = value.replace(token, "[redacted]"),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| redact_token(value, token)),
        Value::Object(values) => {
            *values = std::mem::take(values)
                .into_iter()
                .map(|(key, mut value)| {
                    redact_token(&mut value, token);
                    (key.replace(token, "[redacted]"), value)
                })
                .collect();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    fn mock(
        f: impl FnOnce(String, Value) -> String + Send + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                headers.push_str(&line);
            }
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let response = f(headers, serde_json::from_slice(&body).unwrap());
            socket.write_all(response.as_bytes()).unwrap();
        });
        (url, server)
    }
    fn response(status: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    #[test]
    fn parity_request_and_package_helpers() {
        let data = b"test\x00data";
        let encoded = encode_package(data);
        let (url, server) = mock(move |headers, request| {
            assert!(headers.starts_with("POST /prefix/v1/rpc HTTP/1.1"));
            assert!(headers
                .to_ascii_lowercase()
                .contains("authorization: bearer fixture-key\r\n"));
            assert_eq!(
                request,
                json!({"method":"package","params":{"name":"owl","version":"1.0.0"}})
            );
            response(
                "200 OK",
                &json!({"ok":true,"result":{"package_b64":encoded}}).to_string(),
            )
        });
        let client = RemoteClient::new(&format!("{url}/prefix/"), Some("fixture-key")).unwrap();
        assert_eq!(client.package("owl", "1.0.0").unwrap(), data);
        server.join().unwrap();
        let (url, server) = mock(|headers, request| {
            assert!(!headers.to_ascii_lowercase().contains("authorization:"));
            assert_eq!(
                request,
                json!({"method":"list_skills","params":{"include_unreviewed":false}})
            );
            response("200 OK", r#"{"ok":true,"result":[]}"#)
        });
        let client = RemoteClient::new(&url, None).unwrap();
        assert_eq!(
            client
                .call(
                    "list_skills",
                    json!({"query":null,"include_unreviewed":false,"actor":"ignored"})
                )
                .unwrap(),
            json!([])
        );
        server.join().unwrap();
    }

    #[test]
    fn preserves_error_envelopes_and_redacts_reflected_bearer() {
        let (url, server) = mock(|_, _| {
            response(
                "403 Forbidden",
                r#"{"ok":false,"error":"permission_denied","message":"blocked Bearer fixture-key","detail":["fixture-key"],"fixture-key":"nested"}"#,
            )
        });
        let error = RemoteClient::new(&url, Some("fixture-key"))
            .unwrap()
            .call("info", json!({}))
            .unwrap_err();
        assert_eq!(error.code, "permission_denied");
        assert_eq!(error.message, "blocked Bearer [redacted]");
        assert_eq!(error.details["detail"], json!(["[redacted]"]));
        assert_eq!(error.details["[redacted]"], "nested");
        assert!(!format!("{error:?}").contains("fixture-key"));
        server.join().unwrap();
    }

    #[test]
    fn rejects_credential_urls_and_insecure_bearer_before_connecting() {
        let scheme = "http";
        let synthetic_userinfo = "x:***";
        let credential_url = format!("{scheme}://{synthetic_userinfo}@localhost");
        for url in [
            credential_url.as_str(),
            "http://@localhost",
            "https://example.invalid?",
            "https://example.invalid#",
            "file:///tmp",
        ] {
            assert!(RemoteClient::new(url, None).is_err(), "{url}");
        }
        for url in [
            "http://example.invalid",
            "http://127.1",
            "http://0x7f000001",
            "http://localhost.",
        ] {
            assert!(
                RemoteClient::new(url, Some("fixture-key")).is_err(),
                "{url}"
            );
        }
        assert!(RemoteClient::new("http://example.invalid", None).is_ok());
        assert!(RemoteClient::new("http://[::1]:8080", Some("fixture-key")).is_ok());
        assert!(RemoteClient::new("https://example.invalid", Some("fixture-key")).is_ok());
    }

    #[test]
    fn does_not_follow_redirect_or_allocate_oversized_response() {
        let target = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let destination = format!("http://{}/reflected", target.local_addr().unwrap());
        target.set_nonblocking(true).unwrap();
        let (url, server) = mock(move |_, _| {
            format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {destination}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        });
        let client =
            RemoteClient::with_timeout(&url, Some("fixture-key"), Duration::from_secs(2)).unwrap();
        assert_eq!(
            client.call("info", json!({})).unwrap_err().message,
            "store returned HTTP 307"
        );
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        server.join().unwrap();
        let (url, server) = mock(|_, _| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_RPC_BYTES + 1
            )
        });
        let client = RemoteClient::new(&url, None).unwrap();
        assert_eq!(
            client.call("info", json!({})).unwrap_err().message,
            "registry response exceeds size limit"
        );
        server.join().unwrap();
    }
}
