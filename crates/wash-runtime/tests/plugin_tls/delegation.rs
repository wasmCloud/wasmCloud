//! Real component callers sharing one plugin must retain separate mTLS authority.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use async_trait::async_trait;
use rcgen::{CertificateSigningRequestParams, SanType};
use wash_runtime::host::workload_identity::{
    IdentityGrant, IdentityIssuer, IssueRequest, IssuerError, JwtSvid, MtlsDestination,
    SchedulingLease, WorkloadCredentials, X509Svid, sha256_digest,
};
use wash_runtime::types::{WorkloadState, WorkloadStopRequest};

use super::*;

const DELEGATED_CALLER: &[u8] = include_bytes!("../wasm/delegated_plugin_caller_p3.wasm");

struct CallerIssuer(Arc<Pki>);

#[async_trait]
impl IdentityIssuer for CallerIssuer {
    async fn issue_x509(
        &self,
        request: &IssueRequest<'_>,
        csr: &[u8],
    ) -> Result<X509Svid, IssuerError> {
        let mut csr = CertificateSigningRequestParams::from_der(&csr.to_vec().into()).unwrap();
        csr.params.subject_alt_names = vec![SanType::URI(
            format!("spiffe://acme.test/workload/{}", request.workload_id)
                .try_into()
                .unwrap(),
        )];
        csr.params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        csr.params.is_ca = IsCa::ExplicitNoCa;
        let cert = csr.signed_by(&self.0.issuer).unwrap();
        Ok(X509Svid::new(vec![cert.der().clone()]))
    }

    async fn issue_jwt(&self, _: &IssueRequest<'_>, _: &str) -> Result<JwtSvid, IssuerError> {
        unreachable!("delegated egress does not request JWTs")
    }
}

struct Server {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    _task: tokio_util::task::AbortOnDropHandle<()>,
}

impl Server {
    async fn start(pki: &Pki, raw: bool) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let mut config = pki.server_config(true);
        if !raw {
            Arc::make_mut(&mut config).alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        }
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let accepted = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let (accept_count, close_count) = (accepted.clone(), closed.clone());
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (acceptor, accepted, closed) =
                    (acceptor.clone(), accept_count.clone(), close_count.clone());
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(socket).await else {
                        return;
                    };
                    accepted.fetch_add(1, Ordering::SeqCst);
                    let cert = tls
                        .get_ref()
                        .1
                        .peer_certificates()
                        .unwrap()
                        .first()
                        .unwrap();
                    let (_, cert) = x509_parser::parse_x509_certificate(cert).unwrap();
                    let san = cert.subject_alternative_name().unwrap().unwrap();
                    let identity = san
                        .value
                        .general_names
                        .iter()
                        .find_map(|name| match name {
                            x509_parser::extensions::GeneralName::URI(uri) => Some(uri.to_string()),
                            _ => None,
                        })
                        .unwrap();
                    if raw {
                        let _ = tls.write_all(identity.as_bytes()).await;
                        let _ = tls.shutdown().await;
                        let _ = tls.read_to_end(&mut Vec::new()).await;
                    } else {
                        let service = hyper::service::service_fn(
                            move |_: hyper::Request<hyper::body::Incoming>| {
                                let identity = identity.clone();
                                async move {
                                    Ok::<_, std::convert::Infallible>(hyper::Response::new(
                                        http_body_util::Full::new(bytes::Bytes::from(identity)),
                                    ))
                                }
                            },
                        );
                        let _ = hyper_util::server::conn::auto::Builder::new(
                            hyper_util::rt::TokioExecutor::new(),
                        )
                        .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                        .await;
                    }
                    closed.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        Ok(Self {
            addr,
            accepted,
            closed,
            _task: tokio_util::task::AbortOnDropHandle::new(task),
        })
    }
}

struct TestHost {
    ingress: SocketAddr,
    host: Arc<wash_runtime::host::Host>,
    credentials: WorkloadCredentials,
    quotas: Arc<wash_runtime::host::quota::QuotaRegistry>,
    handler: std::sync::Weak<dyn wash_runtime::host::http::HostHandler>,
}

impl TestHost {
    async fn start(pki: Arc<Pki>, server: &Server, plugin_granted: bool) -> Result<Self> {
        Self::start_with_gate(pki, server, plugin_granted, None).await
    }

    async fn start_with_gate(
        pki: Arc<Pki>,
        server: &Server,
        plugin_granted: bool,
        gate: Option<SocketPolicy>,
    ) -> Result<Self> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(pki.ca_der.clone())?;
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let credentials =
            WorkloadCredentials::new(Arc::new(CallerIssuer(pki.clone())), Arc::new(tls))
                .with_x509_trust("acme.test", vec![pki.ca_der.clone()])?;
        let quotas = wash_runtime::host::quota::QuotaRegistry::new(
            wash_runtime::host::quota::QuotaLimits {
                outbound_http: 1,
                outbound_sockets: 1,
                ..Default::default()
            },
            Some(16),
        );
        let engine = Engine::builder()
            .with_socket_policy(Arc::new(SocketPolicy {
                quotas: Some(quotas.clone()),
                ..(*loopback_policy()).clone()
            }))
            .build()?;
        let ingress = Ingress::builder(
            wash_runtime::host::http::DynamicRouter::default(),
            "127.0.0.1:0".parse()?,
        )
        .build()
        .await?;
        if let Some(gate) = gate {
            use wash_runtime::host::http::HostEgress as _;
            ingress.install_egress_gate(
                wash_runtime::host::egress_policy::EgressAddressGate::from_socket_policy(&gate),
            );
        }
        let addr = ingress.addr();
        let handler: Arc<dyn wash_runtime::host::http::HostHandler> = Arc::new(ingress);
        let weak_handler = Arc::downgrade(&handler);
        let bindings = wash_runtime::plugin::PluginBindings::new().with_plugin(
            wash_runtime::plugin::PluginBindingSet::new(PLUGIN_ID)
                .with_binding("delegated", Default::default())
                .with_binding("denied", Default::default()),
        );
        let builder = HostBuilder::new()
            .with_plugin_bindings(bindings)
            .with_engine(engine.clone())
            .with_http_handler(handler)
            .with_workload_credentials(credentials.clone());
        let hosts = if plugin_granted {
            grants(server.addr)
        } else {
            Arc::from([])
        };
        let plugin = ComponentHostPlugin::builder()
            .id(PLUGIN_ID)
            .wasm(TLS_PLUGIN_WASM)
            .engine(engine)
            .native_plugins(builder.native_plugins())
            .maybe_tls_policy(
                plugin_granted
                    .then(|| caller_tls_policy(server.addr))
                    .transpose()?,
            )
            .allowed_hosts(hosts)
            .allowed_host_loopback_ports(Arc::from([AllowedLoopbackPort::tcp(server.addr.port())]))
            .socket_policy(loopback_policy())
            .maybe_host_ref(Some(builder.host_ref()))
            .build()
            .await?;
        let host = builder
            .with_plugin(Arc::new(plugin))?
            .build()?
            .start()
            .await?;
        Ok(Self {
            ingress: addr,
            host,
            credentials,
            quotas,
            handler: weak_handler,
        })
    }

    async fn caller(
        &self,
        name: &str,
        server: &Server,
        network: bool,
        identity: bool,
    ) -> Result<()> {
        let mut delegated = probe_interface();
        delegated.name = Some("delegated".into());
        let mut denied = probe_interface();
        denied.name = Some("denied".into());
        let resources = LocalResources {
            allowed_hosts: if network {
                grants(server.addr)
            } else {
                Arc::from([])
            },
            allowed_host_loopback_ports: Arc::from([AllowedLoopbackPort::tcp(server.addr.port())]),
            ..Default::default()
        };
        let mut request = component_workload_request(
            "caller",
            name,
            DELEGATED_CALLER,
            resources,
            vec![
                http_incoming_handler_interface(name, None),
                delegated,
                denied,
            ],
        );
        request.workload_id = name.to_string();
        let grant = IdentityGrant::new(
            vec![sha256_digest(DELEGATED_CALLER)],
            SchedulingLease::new(
                b"lease".to_vec(),
                SystemTime::now() + Duration::from_secs(600),
            ),
        )
        .with_mtls_destinations(if identity {
            vec![MtlsDestination::new("127.0.0.1", server.addr.port())?]
        } else {
            Vec::new()
        });
        let response = self
            .host
            .workload_start_with_identity(request, grant)
            .await?;
        assert_eq!(
            response.workload_status.workload_state,
            WorkloadState::Running,
            "{}",
            response.workload_status.message
        );
        if identity {
            timeout(Duration::from_secs(10), async {
                while self.credentials.spiffe_id(name).is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        Ok(())
    }

    async fn request(&self, name: &str, path: &str) -> Result<String> {
        timeout(Duration::from_secs(20), async {
            Ok(reqwest::Client::new()
                .get(format!("http://{}{path}", self.ingress))
                .header("host", name)
                .send()
                .await?
                .text()
                .await?)
        })
        .await
        .context("delegated request timed out")?
    }
}

fn grants(addr: SocketAddr) -> Arc<[wash_runtime::host::allowed_hosts::AllowedHost]> {
    Arc::from([
        format!("https://{addr}").parse().unwrap(),
        format!("tls://{addr}").parse().unwrap(),
    ])
}

fn caller_tls_policy(addr: SocketAddr) -> Result<Arc<wash_runtime::plugin::PluginTlsPolicy>> {
    use wash_runtime::plugin::{PluginAllowedHost, PluginTlsPolicy, TlsCatalog, TlsGrant};
    let catalog = TlsCatalog::empty()?;
    let grant = TlsGrant::default().with_caller_identity(true);
    let entries = vec![
        PluginAllowedHost {
            host: format!("https://{addr}").parse()?,
            tls: Some(grant.clone()),
        },
        PluginAllowedHost {
            host: format!("tls://{addr}").parse()?,
            tls: Some(grant),
        },
    ];
    Ok(Arc::new(
        PluginTlsPolicy::from_grants(&entries, &catalog)?.expect("callerIdentity policy"),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_callers_present_their_own_identity_over_http_and_grpc() -> Result<()> {
    let pki = Arc::new(Pki::new());
    let server = Server::start(&pki, false).await?;
    let host = TestHost::start(pki, &server, true).await?;
    host.caller("caller-a", &server, true, true).await?;
    host.caller("caller-b", &server, true, true).await?;
    for grpc in [false, true] {
        let path = format!("/http?endpoint=https://{}&grpc={grpc}", server.addr);
        let (first, second) = tokio::join!(
            host.request("caller-a", &path),
            host.request("caller-b", &path)
        );
        assert_eq!(first?, "spiffe://acme.test/workload/caller-a");
        assert_eq!(second?, "spiffe://acme.test/workload/caller-b");
    }
    assert_eq!(
        server.accepted.load(Ordering::SeqCst),
        4,
        "no connection sharing across invocations"
    );
    host.credentials.revoke("caller-a");
    let path = format!("/http?endpoint=https://{}", server.addr);
    assert!(host.request("caller-a", &path).await?.starts_with("error:"));
    assert_eq!(
        host.request("caller-b", &path).await?,
        "spiffe://acme.test/workload/caller-b"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegation_requires_the_caller_identity_grant_and_both_network_grants() -> Result<()> {
    let pki = Arc::new(Pki::new());
    let server = Server::start(&pki, false).await?;
    let host = TestHost::start(pki.clone(), &server, true).await?;
    host.caller("allowed", &server, true, true).await?;
    host.caller("no-network", &server, false, true).await?;
    host.caller("no-identity", &server, true, false).await?;
    let path = format!("/http?endpoint=https://{}", server.addr);
    for name in ["no-network", "no-identity"] {
        assert!(host.request(name, &path).await?.starts_with("error:"));
    }
    assert!(
        host.request("allowed", &path.replace("https:", "http:"))
            .await?
            .contains("HttpRequestDenied")
    );
    let denied_host = TestHost::start(pki, &server, false).await?;
    denied_host
        .caller("denied-plugin", &server, true, true)
        .await?;
    assert!(
        denied_host
            .request("denied-plugin", &path)
            .await?
            .contains("HttpRequestDenied")
    );
    assert_eq!(
        server.accepted.load(Ordering::SeqCst),
        0,
        "denied calls never reach the TLS server"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_connections_cannot_escape_their_invocation_or_survive_redeployment() -> Result<()> {
    let pki = Arc::new(Pki::new());
    let server = Server::start(&pki, true).await?;
    let host = TestHost::start(pki, &server, true).await?;
    host.caller("caller-a", &server, true, true).await?;
    host.caller("caller-b", &server, true, true).await?;
    let path = format!("/dial?endpoint=tls://{}", server.addr);
    for next in ["caller-a", "caller-b"] {
        assert_eq!(
            host.request("caller-a", &format!("{path}&mode=save"))
                .await?,
            "saved"
        );
        let denied = host.request(next, &format!("{path}&mode=reuse")).await?;
        assert!(denied.starts_with("error:"), "{denied}");
    }
    assert_eq!(
        host.request("caller-a", &format!("{path}&mode=save"))
            .await?,
        "saved"
    );
    host.host
        .workload_stop(WorkloadStopRequest {
            workload_id: "caller-a".into(),
        })
        .await?;
    host.caller("caller-a", &server, true, true).await?;
    let denied = host
        .request("caller-a", &format!("{path}&mode=reuse"))
        .await?;
    assert!(denied.starts_with("error:"), "{denied}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_raw_tls_closes_when_the_call_ends_and_saved_connections_are_denied() -> Result<()> {
    let pki = Arc::new(Pki::new());
    let server = Server::start(&pki, true).await?;
    let host = TestHost::start(pki, &server, true).await?;
    host.caller("caller-a", &server, true, true).await?;
    host.caller("caller-b", &server, true, true).await?;
    let path = format!("/dial?endpoint=tls://{}", server.addr);
    let quota = host.quotas.for_guest("caller-a");
    let held = quota.try_acquire_outbound_socket().unwrap();
    let denied = host.request("caller-a", &path).await?;
    assert!(denied.contains("quota exhausted"), "{denied}");
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    drop(held);
    assert_eq!(
        host.request("caller-a", &path).await?,
        "spiffe://acme.test/workload/caller-a"
    );
    assert_eq!(
        host.request("caller-a", &format!("{path}&mode=save"))
            .await?,
        "saved"
    );
    timeout(Duration::from_secs(5), async {
        while server.closed.load(Ordering::SeqCst) != 2 || quota.outbound_sockets_available() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("idle retained socket should close at invocation completion")?;
    let denied = host
        .request("caller-b", &format!("{path}&mode=reuse"))
        .await?;
    assert!(denied.starts_with("error:"), "{denied}");
    assert_eq!(server.accepted.load(Ordering::SeqCst), 2);
    assert_eq!(quota.outbound_sockets_available(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_live_call_cannot_use_the_original_callers_connection() -> Result<()> {
    let pki = Arc::new(Pki::new());
    let server = Server::start(&pki, true).await?;
    let host = Arc::new(TestHost::start(pki, &server, true).await?);
    host.caller("caller-a", &server, true, true).await?;
    host.caller("caller-b", &server, true, true).await?;
    let dial_path = format!("/dial?endpoint=tls://{}", server.addr);
    let http_path = format!("/http?endpoint=https://{}", server.addr);
    let pending_host = host.clone();
    let holding = format!("{dial_path}&mode=hold");
    let pending = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        pending_host.request("caller-a", &holding).await
    }));
    timeout(Duration::from_secs(10), async {
        while host
            .request("caller-b", &format!("{http_path}&mode=holding"))
            .await?
            != "holding"
        {
            tokio::task::yield_now().await;
        }
        anyhow::Ok(())
    })
    .await??;
    let denied = host
        .request("caller-b", &format!("{dial_path}&mode=reuse"))
        .await?;
    assert!(denied.starts_with("error:"), "{denied}");
    host.request("caller-b", &format!("{http_path}&mode=release"))
        .await?;
    assert_eq!(pending.await??, "released");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_handlers_host_gate_cannot_be_bypassed_by_delegation() -> Result<()> {
    let pki = Arc::new(Pki::new());
    let server = Server::start(&pki, false).await?;
    let host = TestHost::start_with_gate(pki, &server, true, Some(SocketPolicy::default())).await?;
    host.caller("caller-a", &server, true, true).await?;
    for path in [
        format!("/http?endpoint=https://{}", server.addr),
        format!("/dial?endpoint=tls://{}", server.addr),
    ] {
        let denied = host.request("caller-a", &path).await?;
        assert!(denied.starts_with("error:"), "{denied}");
    }
    assert_eq!(server.accepted.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retained_connection_does_not_keep_the_host_http_handler_alive() -> Result<()> {
    let pki = Arc::new(Pki::new());
    let server = Server::start(&pki, true).await?;
    let host = TestHost::start(pki, &server, true).await?;
    host.caller("caller-a", &server, true, true).await?;
    let path = format!("/dial?endpoint=tls://{}&mode=save", server.addr);
    assert_eq!(host.request("caller-a", &path).await?, "saved");
    let handler = host.handler.clone();
    drop(host);
    timeout(Duration::from_secs(5), async {
        while handler.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("a retained connection must not pin the host HTTP handler")?;
    Ok(())
}
