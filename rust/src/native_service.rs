//! Experimental local native service adapters. The Rust release does not
//! replace the supported Python service yet.

use crate::{
    http_transport::{LoopbackServer, RpcError, StaticAsset},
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
    let info = Registry::open(&root)?.info(&location, version)?;
    let store_id = info["store_id"]
        .as_str()
        .ok_or_else(|| io::Error::other("registry has no store id"))?
        .to_owned();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let server = LoopbackServer::bind(address, store_id, version.to_owned())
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
