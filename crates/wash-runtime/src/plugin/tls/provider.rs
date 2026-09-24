//! Plugin grant selection for Wasmtime's `wasi:tls` implementation.

use std::pin::Pin;
use std::sync::Arc;

use wasmtime_wasi_tls::{Error, TlsProvider, TlsStream, TlsTransport};

use super::PluginTlsPolicy;

pub(crate) struct PluginTlsProvider {
    policy: Option<Arc<PluginTlsPolicy>>,
}

impl PluginTlsProvider {
    pub(crate) fn new(policy: Option<Arc<PluginTlsPolicy>>) -> Self {
        Self { policy }
    }
}

impl TlsProvider for PluginTlsProvider {
    fn connect(
        &self,
        server_name: String,
        transport: Box<dyn TlsTransport>,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn TlsStream>, Error>> + Send>> {
        let policy = self.policy.clone();
        Box::pin(async move {
            let trust = policy
                .and_then(|policy| policy.for_server_name(&server_name))
                .ok_or_else(|| {
                    Error::msg(format!(
                        "no allowedHosts entry granting all of {server_name:?}, with no port or \
                     scheme, declares `tls` for this plugin; wasi:tls sees only the server name"
                    ))
                })?;
            let name = rustls::pki_types::ServerName::try_from(server_name)
                .map_err(|err| Error::msg(format!("invalid TLS server name: {err}")))?;
            let connector = tokio_rustls::TlsConnector::from(Arc::new(trust.connection_config()));
            let stream = connector
                .connect(name, transport)
                .await
                .map_err(Error::from)?;
            Ok(Box::new(stream) as Box<dyn TlsStream>)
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
