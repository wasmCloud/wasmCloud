//! Integration test for TLS-enabled HTTP server
//!
//! Verifies that HTTPS requests are correctly handled when the HTTP server
//! is configured with TLS via `Ingress::new_with_tls()`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};
use std::{path::Path, time::Duration};
use tokio::time::timeout;

use wash_runtime::types::{LocalResources, WorkloadStartRequest};

use crate::common;
use common::{
    component_workload_request, http_only_host_interfaces, start_host_with_tls, start_running,
};

const HTTP_HANDLER_P2_WASM: &[u8] = include_bytes!("wasm/http_handler_p2.wasm");

/// Generate a self-signed certificate and private key for `localhost`,
/// write them to a temp directory, and return the paths.
///
/// The returned `TempDir` must be held alive for the duration of the test.
fn generate_test_certs() -> Result<(tempfile::TempDir, std::path::PathBuf, std::path::PathBuf)> {
    let dir = tempfile::TempDir::new()?;

    let certified_key =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "foo".to_string()])
            .context("failed to generate self-signed certificate")?;

    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");

    std::fs::write(&cert_path, certified_key.cert.pem())?;
    std::fs::write(&key_path, certified_key.signing_key.serialize_pem())?;

    Ok((dir, cert_path, key_path))
}

/// A `reqwest::Client` that trusts only the given self-signed certificate.
///
/// It stays on HTTP/1.1 so the `Host` header, not `:authority`, picks the
/// route; [`test_https_routes_http2_by_authority`] covers HTTP/2.
fn build_tls_client(cert_path: &Path) -> Result<reqwest::Client> {
    let cert_pem = std::fs::read(cert_path)?;
    let cert = reqwest::Certificate::from_pem(&cert_pem)?;
    reqwest::Client::builder()
        .tls_certs_only([cert])
        .http1_only()
        .build()
        .context("failed to build TLS client")
}

/// A guest that answers "hello from p2", routed by the `foo` host name.
fn hello_request() -> WorkloadStartRequest {
    component_workload_request(
        "http-handler-p2.wasm",
        "http-handler-tls",
        HTTP_HANDLER_P2_WASM,
        LocalResources::default(),
        http_only_host_interfaces("foo"),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_https_request_succeeds() -> Result<()> {
    let (_dir, cert_path, key_path) = generate_test_certs()?;
    let (addr, host) = start_host_with_tls(&cert_path, &key_path).await?;
    start_running(&host, hello_request()).await?;

    let client = build_tls_client(&cert_path)?;
    let response = timeout(
        Duration::from_secs(10),
        client
            .get(format!("https://localhost:{}/", addr.port()))
            .header("HOST", "foo")
            .send(),
    )
    .await
    .context("HTTPS request timed out")?
    .context("Failed to make HTTPS request")?;

    assert!(
        response.status().is_success(),
        "HTTPS request failed with status {}",
        response.status(),
    );
    assert_eq!(response.text().await?, "hello from p2");

    Ok(())
}

/// Over HTTP/2 the route comes from `:authority`, so the client resolves the
/// routed host name to the listener rather than overriding `Host`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_https_routes_http2_by_authority() -> Result<()> {
    let (_dir, cert_path, key_path) = generate_test_certs()?;
    let (addr, host) = start_host_with_tls(&cert_path, &key_path).await?;

    start_running(&host, hello_request()).await?;

    let cert = reqwest::Certificate::from_pem(&std::fs::read(&cert_path)?)?;
    let client = reqwest::Client::builder()
        .tls_certs_only([cert])
        .resolve("foo", addr)
        .build()
        .context("failed to build TLS client")?;

    let response = timeout(
        Duration::from_secs(10),
        client.get(format!("https://foo:{}/", addr.port())).send(),
    )
    .await
    .context("HTTP/2 request timed out")?
    .context("Failed to make HTTP/2 request")?;

    assert_eq!(response.version(), reqwest::Version::HTTP_2);
    assert!(
        response.status().is_success(),
        "HTTP/2 request failed with status {}",
        response.status(),
    );
    assert_eq!(response.text().await?, "hello from p2");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_https_rejects_plain_http() -> Result<()> {
    let (_dir, cert_path, key_path) = generate_test_certs()?;
    let (addr, _host) = start_host_with_tls(&cert_path, &key_path).await?;

    // A plain HTTP client should not be able to talk to an HTTPS server
    let client = reqwest::Client::new();
    let result = timeout(
        Duration::from_secs(5),
        client
            .get(format!("http://localhost:{}/", addr.port()))
            .send(),
    )
    .await;

    match result {
        Err(_) => {}     // Timeout — expected
        Ok(Err(_)) => {} // Connection error — expected
        Ok(Ok(resp)) => {
            panic!(
                "Plain HTTP request to HTTPS server should fail, got status {}",
                resp.status()
            );
        }
    }

    Ok(())
}
