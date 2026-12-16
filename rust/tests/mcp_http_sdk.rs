#![cfg(any(target_os = "linux", target_os = "macos"))]

use rmcp::{
    model::{CallToolRequestParams, ProtocolVersion, ReadResourceRequestParams, ResourceContents},
    service::{ClientLifecycleMode, ClientServiceExt},
    transport::{
        streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
    },
    ServiceExt,
};
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::test]
async fn official_sdk_client_discovers_the_authenticated_http_cli() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let temp = tempfile::tempdir().unwrap();
        let temp = temp.path().canonicalize().unwrap();
        let root = temp.join("registry");
        let key = temp.join("bearer");
        skillstore_port::init::init(&root, &["reviewer".to_owned()], "reader", "human").unwrap();
        skillstore_port::access_tokens::mint_to_file(
            &root,
            "reader",
            "agent",
            false,
            "2026-12-16T00:00:00Z",
            &key,
        )
        .unwrap();
        let fixture = temp.join("source");
        std::fs::create_dir(&fixture).unwrap();
        std::fs::write(
            fixture.join("SKILL.md"),
            "---\nname: sdk-fixture\ndescription: Offline SDK fixture\n---\nContents\n",
        )
        .unwrap();
        std::fs::write(fixture.join("example.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let cli = env!("CARGO_BIN_EXE_skillstore-rust");
        let submitted = tokio::process::Command::new(cli)
            .arg("--store")
            .arg(&root)
            .args(["--actor", "author", "submit"])
            .arg(&fixture)
            .args([
                "1.0.0",
                "--source",
                "https://example.invalid/fixture",
                "--revision",
                "fixture",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            submitted.status.success(),
            "{}",
            String::from_utf8_lossy(&submitted.stderr)
        );
        let approved = tokio::process::Command::new(cli)
            .arg("--store")
            .arg(&root)
            .args([
                "--actor",
                "reviewer",
                "review",
                "sdk-fixture",
                "1.0.0",
                "approve",
                "--note",
                "Fixture",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            approved.status.success(),
            "{}",
            String::from_utf8_lossy(&approved.stderr)
        );
        let token = std::fs::read_to_string(&key).unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_skillstore-rust"))
            .arg("--store")
            .arg(&root)
            .args(["serve-mcp", "--port", "0", "--skills"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let startup = stderr.next_line().await.unwrap().unwrap();
        let url = startup
            .strip_prefix("Skillstore Rust MCP listening on ")
            .unwrap();
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp"));
        let no_auth = StreamableHttpClientTransport::from_uri(url);
        assert!(().serve(no_auth).await.is_err());
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token.trim()),
        );
        let client = ()
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .unwrap();
        assert_eq!(
            client.peer_info().unwrap().protocol_version,
            ProtocolVersion::V_2026_07_28
        );
        let tools = client.list_all_tools().await.unwrap();
        assert_eq!(tools.len(), 2);
        let reply = client
            .call_tool(CallToolRequestParams::new("skillstore_search"))
            .await
            .unwrap();
        assert_eq!(reply.is_error, Some(false));
        let results: Value = reply.into_typed().unwrap();
        assert_eq!(results[0]["name"], "sdk-fixture");
        let resources = client.list_all_resources().await.unwrap();
        let example = resources
            .iter()
            .find(|item| item.uri.ends_with("/example.wasm"))
            .unwrap();
        let result = client
            .read_resource(ReadResourceRequestParams::new(&example.uri))
            .await
            .unwrap();
        match &result.contents[0] {
            ResourceContents::BlobResourceContents {
                blob, mime_type, ..
            } => {
                assert_eq!(mime_type.as_deref(), Some("application/wasm"));
                assert_eq!(blob, "AGFzbQEAAAA=");
            }
            other => panic!("expected a verified binary resource, got {other:?}"),
        }
        assert_eq!(
            skillstore_port::access_tokens::revoke(&root, "reader").unwrap(),
            1
        );
        assert!(client
            .call_tool(CallToolRequestParams::new("skillstore_search"))
            .await
            .is_err());
        client.cancel().await.unwrap();
        child.kill().await.unwrap();
    })
    .await
    .unwrap();
}
