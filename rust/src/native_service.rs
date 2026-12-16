//! Experimental local native service adapters. The Rust release does not
//! replace the supported Python service yet.

use crate::{
    http_transport::{HttpServer, RpcError, StaticAsset},
    registry::Registry,
};
use std::{error::Error, io, net::SocketAddr, path::Path};

fn asset(path: &str) -> Option<StaticAsset> {
    const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
    let (bytes, content_type): (&[u8], &str) = match path {
        "/" => (
            include_bytes!("../web_assets/index.html"),
            "text/html; charset=utf-8",
        ),
        "/ui/app.js" => (
            include_bytes!("../web_assets/app.js"),
            "text/javascript; charset=utf-8",
        ),
        "/ui/app.css" => (
            include_bytes!("../web_assets/app.css"),
            "text/css; charset=utf-8",
        ),
        "/ui/favicon.svg" => (
            include_bytes!("../web_assets/favicon.svg"),
            "image/svg+xml; charset=utf-8",
        ),
        _ => return None,
    };
    Some(StaticAsset {
        bytes,
        content_type,
        csp: CSP,
    })
}

pub fn serve(
    root: impl AsRef<Path>,
    address: SocketAddr,
    private_read: bool,
) -> Result<(), Box<dyn Error>> {
    let root = root.as_ref().canonicalize()?;
    let location = root
        .to_str()
        .ok_or_else(|| io::Error::other("registry path is not UTF-8"))?
        .to_owned();
    let version = env!("CARGO_PKG_VERSION");
    let info = crate::recovery::open(&root)?.info(&location, version)?;
    let store_id = info["store_id"]
        .as_str()
        .ok_or_else(|| io::Error::other("registry has no store id"))?
        .to_owned();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let server = HttpServer::bind(address, store_id, version.to_owned(), private_read)
            .await?
            .with_assets(asset);
        // Port 0 is useful for a local transient test. Never print tokens or RPC arguments.
        eprintln!(
            "Skillstore Rust listening on http://{}",
            server.local_addr()?
        );
        server
            .serve(move |request| {
                crate::rpc_dispatch::native_http(&root, &location, version, private_read, request)
                    .map_err(|e| RpcError {
                        status: e.status,
                        payload: e.body,
                    })
            })
            .await
    })?;
    Ok(())
}

pub fn serve_mcp(
    root: impl AsRef<Path>,
    port: u16,
    enable_skills: bool,
) -> Result<(), Box<dyn Error>> {
    use crate::{
        mcp_http_rpc::CallError,
        mcp_http_transport::{Authorizer, Dispatcher, McpHttpServer},
        registry::RegistryError,
    };
    use std::sync::Arc;
    let root = root.as_ref().canonicalize()?;
    crate::recovery::open(&root)?;
    let catalog_root = root.clone();
    let skills_root = root.clone();
    let skills: Option<Arc<Dispatcher>> = enable_skills.then(|| {
        Arc::new(
            move |method: &str, params: &serde_json::Map<String, serde_json::Value>| {
                let registry = Registry::open(&skills_root).map_err(|_| CallError::Unavailable)?;
                crate::mcp_skills::call(&registry, method, params)
            },
        ) as Arc<Dispatcher>
    });
    let authorize: Arc<Authorizer> = Arc::new(move |bearer| {
        crate::access_tokens::authenticate(&root, Some(&format!("Bearer {bearer}")))
            .is_ok_and(|actor| actor.is_some_and(|actor| actor.authenticated))
    });
    let catalog: Arc<Dispatcher> = Arc::new(move |tool, params| {
        let store = Registry::open(&catalog_root).map_err(|_| CallError::Unavailable)?;
        let arg = |key| params.get(key).and_then(serde_json::Value::as_str);
        let result = match tool {
            "skillstore_search" => store
                .list_skills(arg("query"), false)
                .map(|rows| serde_json::json!(rows)),
            "skillstore_inspect" => match (arg("name"), arg("version")) {
                (Some(name), Some(version)) => store.release(name, version),
                (Some(name), None) => store.latest_reviewed(name),
                _ => return Err(CallError::NotFound),
            },
            _ => return Err(CallError::NotFound),
        };
        match result {
            Ok(result) => Ok(result),
            Err(
                RegistryError::NotFound(_)
                | RegistryError::LookupNotFound(_)
                | RegistryError::InvalidVersion,
            ) => Err(CallError::NotFound),
            Err(RegistryError::NoReviewedRelease) => Err(CallError::NotReviewed),
            Err(_) => Err(CallError::Unavailable),
        }
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let server = McpHttpServer::bind(port, env!("CARGO_PKG_VERSION").to_owned()).await?;
        eprintln!(
            "Skillstore Rust MCP listening on http://{}/mcp",
            server.local_addr()?
        );
        server.serve(authorize, catalog, skills).await
    })?;
    Ok(())
}
