//! HTTP clients for wash's own requests, such as WIT archive downloads and
//! update checks.

use anyhow::Context as _;
use wash_runtime::host::http_client::{ClientTlsOptions, TrustRoots};

/// A reqwest client builder that trusts the compiled-in webpki roots as well
/// as the platform's native store.
///
/// reqwest's `rustls` feature verifies servers against the platform store
/// alone, which is empty in minimal containers that ship no CA bundle. The
/// webpki roots keep public hosts reachable there, and the native store keeps
/// corporate or `SSL_CERT_FILE` roots working everywhere else.
pub(crate) fn client_builder() -> anyhow::Result<reqwest::ClientBuilder> {
    let tls = ClientTlsOptions::new(TrustRoots::WebpkiAndNative)
        .build()
        .context("failed to build the TLS configuration for HTTP requests")?;
    Ok(reqwest::Client::builder().tls_backend_preconfigured((*tls).clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// reqwest only accepts a preconfigured backend from the rustls version it
    /// was built against, and rejects any other at `build` time.
    #[test]
    fn preconfigured_tls_is_accepted() {
        client_builder()
            .unwrap()
            .build()
            .expect("reqwest must accept wash-runtime's rustls configuration");
    }
}
