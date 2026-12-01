//! An embedder's process-wide key provider must also load ingress keys.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, ensure};
use rustls::crypto::{CryptoProvider, KeyProvider};
use rustls::pki_types::PrivateKeyDer;
use rustls::sign::SigningKey;
use wash_runtime::host::http::{DevRouter, Ingress, TlsConfig};

static KEY_LOADS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct CountingKeyProvider;

impl KeyProvider for CountingKeyProvider {
    fn load_private_key(
        &self,
        key: PrivateKeyDer<'static>,
    ) -> Result<Arc<dyn SigningKey>, rustls::Error> {
        KEY_LOADS.fetch_add(1, Ordering::SeqCst);
        rustls::crypto::aws_lc_rs::default_provider()
            .key_provider
            .load_private_key(key)
    }
}

// A separate test binary isolates rustls's process-wide provider from other tests.
#[tokio::test]
async fn ingress_uses_the_installed_key_provider() -> Result<()> {
    let provider = CryptoProvider {
        key_provider: &CountingKeyProvider,
        ..rustls::crypto::aws_lc_rs::default_provider()
    };
    ensure!(
        provider.install_default().is_ok(),
        "provider was already installed"
    );
    let dir = tempfile::tempdir()?;
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    std::fs::write(&cert, certified.cert.pem())?;
    std::fs::write(&key, certified.signing_key.serialize_pem())?;

    let _ingress = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse()?)
        .tls(TlsConfig::new(cert, key))
        .build()
        .await?;
    assert_eq!(KEY_LOADS.load(Ordering::SeqCst), 1);
    Ok(())
}
