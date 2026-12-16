//! Plugin grant selection for Wasmtime's `wasi:tls` implementation.

use std::pin::Pin;
use std::sync::Arc;

use wasmtime_wasi_tls::{Error, TlsProvider, TlsStream, TlsTransport};

use super::PluginTlsPolicy;

pub(crate) struct PluginTlsProvider {
    policy: Option<Arc<PluginTlsPolicy>>,
    fallback: Option<crate::engine::ctx::SharedTlsProvider>,
}

impl PluginTlsProvider {
    #[cfg(test)]
    pub(crate) fn new(policy: Option<Arc<PluginTlsPolicy>>) -> Self {
        Self {
            policy,
            fallback: None,
        }
    }

    /// Use `fallback` (an embedder-supplied `EngineBuilder::with_tls_provider`)
    /// only when the plugin declared no `tls` grants at all. When a plugin
    /// declares any `tls` grant, `policy` governs every handshake. Note that
    /// an embedder's fallback provider is responsible for its own client
    /// identity policy.
    pub(crate) fn with_fallback(
        policy: Option<Arc<PluginTlsPolicy>>,
        fallback: Option<crate::engine::ctx::SharedTlsProvider>,
    ) -> Self {
        Self { policy, fallback }
    }
}

impl TlsProvider for PluginTlsProvider {
    fn connect(
        &self,
        server_name: String,
        transport: Box<dyn TlsTransport>,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn TlsStream>, Error>> + Send>> {
        let policy = self.policy.clone();
        let fallback = self.fallback.clone();
        if policy.is_none()
            && let Some(fallback) = fallback
        {
            return fallback.connect(server_name, transport);
        }
        Box::pin(async move {
            let trust = policy
                .and_then(|policy| policy.for_server_name(&server_name))
                .ok_or_else(|| {
                    Error::msg(format!(
                        "no allowedHosts entry granting all of {server_name:?}, with no port or \
                     scheme, declares `tls` for this plugin; wasi:tls sees only the server name"
                    ))
                })?;
            if trust.grant().is_caller_identity() {
                return Err(Error::msg(
                    "wasi:tls/client cannot present a caller identity; use wasi:http/client",
                ));
            }
            if let Some(name) = trust.expired_identity() {
                return Err(Error::msg(format!(
                    "identity '{name}' has expired, and this connection must present it"
                )));
            }
            let name = rustls::pki_types::ServerName::try_from(server_name)
                .map_err(|err| Error::msg(format!("invalid TLS server name: {err}")))?;
            let connector = tokio_rustls::TlsConnector::from(trust.client_config());
            let stream = connector
                .connect(name, transport)
                .await
                .map_err(crate::engine::tls::rustls_to_wasi_error)?;
            Ok(Box::new(crate::engine::tls::RustlsTlsStream::from(stream)) as Box<dyn TlsStream>)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::AsyncReadExt as _;

    use super::*;
    use crate::plugin::{PluginAllowedHost, TlsCatalog, TlsGrant};

    #[tokio::test]
    async fn missing_or_endpoint_only_grants_fail_before_writing() {
        crate::init_crypto();
        let catalog = TlsCatalog::empty().unwrap();
        let mut policies = vec![None];
        for host in ["other.internal", "api.internal:443"] {
            policies.push(
                PluginTlsPolicy::from_grants(
                    &[PluginAllowedHost {
                        host: host.parse().unwrap(),
                        tls: Some(TlsGrant::default()),
                    }],
                    &catalog,
                )
                .unwrap()
                .map(Arc::new),
            );
        }
        for policy in policies {
            let provider = PluginTlsProvider::new(policy);
            let (transport, mut peer) = tokio::io::duplex(128);
            assert!(
                provider
                    .connect("api.internal".into(), Box::new(transport))
                    .await
                    .is_err()
            );
            let mut byte = [0];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), peer.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        }
    }
}
