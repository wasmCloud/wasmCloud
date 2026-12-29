//! Integration test for allowed_hosts policy on outgoing HTTP requests.
//!
//! Uses the http-allowed-hosts component which:
//! - `/example` makes an outgoing request to `example.com`
//! - `/org`     makes an outgoing request to `example.org` (unrelated domain)
//! - `/www`     makes an outgoing request to `www.example.com` (subdomain)
//! - `/example-80`, `/example-2375`, `/example-https`, `/example-https-8443`,
//!   `/www-https` and `/www-https-8443` make requests on explicit ports and
//!   schemes
//!
//! [`FakeOutgoingHandler`] intercepts the egress, so these three names are
//! never actually resolved or dialed. They exist purely as distinct authorities
//! that exercise the three match outcomes the policy matcher distinguishes:
//! - exact host match           (`/example` vs policy `example.com`)
//! - unrelated host             (`/org`     vs policy `example.com`)
//! - subdomain of policy host   (`/www`     vs policy `example.com` or `*.example.com`)
//!
//! The fixture reports the policy outcome via its own status, not the
//! upstream's:
//! - 200 OK — request was permitted by policy and reached the outgoing
//!   handler, which is stubbed to a synthetic 200, so the real network is
//!   never touched and runs are deterministic
//! - 403 Forbidden — denied by the host's allowed_hosts policy
//! - 502 Bad Gateway — any other client error from the fixture's perspective

#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};
use std::sync::Arc;

use wash_runtime::{
    engine::Engine,
    host::{
        HostApi, HostBuilder,
        http::{DynamicRouter, Ingress},
    },
    plugin::{wasi_config::DynamicConfig, wasi_logging::TracingLogger},
    types::{LocalResources, WorkloadStartRequest},
};

use crate::common;
use common::{
    component_workload_request, egress::FakeOutgoingHandler, http_only_host_interfaces, req,
    start_running,
};

const HTTP_ALLOWED_HOSTS_WASM: &[u8] = include_bytes!("wasm/http_allowed_hosts.wasm");

async fn start_host() -> Result<(std::net::SocketAddr, impl HostApi)> {
    let engine = Engine::builder().build()?;
    let ingress = Ingress::builder(DynamicRouter::default(), "127.0.0.1:0".parse()?)
        .outgoing_handler(FakeOutgoingHandler)
        .build()
        .await?;
    let bound_addr = ingress.addr();
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_http_handler(Arc::new(ingress))
        .with_plugin(Arc::new(TracingLogger::default()))?
        .with_plugin(Arc::new(DynamicConfig::default()))?
        .build()?;

    let host = host.start().await.context("Failed to start host")?;
    Ok((bound_addr, host))
}

/// The fixture under the `allowed_hosts` policy, reachable at `host_header`.
fn allowed_hosts_workload(
    host_header: &str,
    allowed_hosts: &[&str],
) -> Result<WorkloadStartRequest> {
    let parsed = allowed_hosts
        .iter()
        .map(|entry| entry.parse())
        .collect::<Result<Vec<wash_runtime::host::allowed_hosts::AllowedHost>, _>>()
        .with_context(|| format!("invalid allowed_hosts entry in {allowed_hosts:?}"))?;
    Ok(component_workload_request(
        "http-allowed-hosts.wasm",
        host_header,
        HTTP_ALLOWED_HOSTS_WASM,
        LocalResources {
            allowed_hosts: parsed.into(),
            ..Default::default()
        },
        http_only_host_interfaces(host_header),
    ))
}

/// A policy, and the status the fixture reports for each path under it.
type PolicyCase = (&'static [&'static str], &'static [(&'static str, u16)]);

/// How entries match is unit tested beside `AllowedHost`. This checks that each
/// kind of policy reaches the matcher from the workload, and that the URI the
/// guest asked for is what it is matched against.
const POLICY_CASES: &[PolicyCase] = &[
    // No entries deny everything. Unrestricted egress is the explicit `*`,
    // which the wash config layer supplies when `allowedHosts` is omitted.
    (&[], &[("/www", 403), ("/example", 403), ("/org", 403)]),
    (&["*"], &[("/www", 200), ("/example", 200), ("/org", 200)]),
    // A bare host is exact: neither an unrelated host nor a subdomain. With no
    // port, it admits every port.
    (
        &["example.com"],
        &[
            ("/example", 200),
            ("/example-2375", 200),
            ("/org", 403),
            ("/www", 403),
        ],
    ),
    // A wildcard needs a non-empty prefix, so the bare domain stays out.
    (
        &["*.example.com"],
        &[("/www", 200), ("/example", 403), ("/org", 403)],
    ),
    // A URL entry pins its scheme, and `/example` is plain HTTP.
    //
    // Ports compare the effective port on both sides. An entry with a scheme
    // and no port means that scheme's default, and an explicit default port
    // (`:80`, `:443`) stays pinned even though URL parsing drops it.
    (
        &["https://example.com"],
        &[
            ("/example", 403),
            ("/example-https", 200),
            ("/example-https-8443", 403),
        ],
    ),
    (
        &["https://example.com:443"],
        &[("/example-https", 200), ("/example-https-8443", 403)],
    ),
    (
        &["https://example.com:8443"],
        &[("/example-https-8443", 200), ("/example-https", 403)],
    ),
    (
        &["https://*.example.com"],
        &[("/www-https", 200), ("/www-https-8443", 403)],
    ),
    (
        &["http://example.com"],
        &[
            ("/example", 200),
            ("/example-80", 200),
            ("/example-2375", 403),
        ],
    ),
    (
        &["http://example.com:80"],
        &[
            ("/example", 200),
            ("/example-80", 200),
            ("/example-2375", 403),
        ],
    ),
    (
        &["example.com:80"],
        &[
            ("/example", 200),
            ("/example-80", 200),
            ("/example-2375", 403),
        ],
    ),
    (
        &["example.com:443"],
        &[("/example-https", 200), ("/example-https-8443", 403)],
    ),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_allowed_hosts_policies() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let (addr, host) = start_host().await?;
    let client = reqwest::Client::new();
    let mut failures = Vec::new();
    for (index, (policy, requests)) in POLICY_CASES.iter().enumerate() {
        let host_header = format!("policy-{index}.test");
        start_running(&host, allowed_hosts_workload(&host_header, policy)?).await?;
        for (path, expected) in *requests {
            let (status, body) = req(&client, &addr, &host_header, path)
                .await
                .with_context(|| format!("{path} under policy {policy:?}"))?;
            if status.as_u16() != *expected {
                failures.push(format!(
                    "{path} under policy {policy:?}: expected {expected}, got {status} ({body})"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}
