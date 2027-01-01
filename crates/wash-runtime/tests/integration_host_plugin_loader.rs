//! Tests for [`wash_runtime::plugin::component_host::load_component_plugin`] —
//! the production loader that resolves a [`ComponentPluginSpec`] (from a
//! `wash host --host-plugin` flag or a `wash dev` config entry) to a
//! ready-to-register plugin, from a file and from an in-process OCI registry.
#![cfg(feature = "host-component-plugins")]

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use wash_runtime::component_source::ComponentSource;
use wash_runtime::engine::Engine;
use wash_runtime::oci::{OciConfig, OciPullPolicy};
use wash_runtime::plugin::component_host::load_component_plugin;
use wash_runtime::plugin::wasmcloud_secrets::WasmcloudSecrets;
use wash_runtime::plugin::{ComponentPluginSpec, HostPlugin};

use crate::common::oci_registry::{Image, Registry};

/// A plugin that exports `acme:kv/store` and imports a `wasmcloud:secrets`
/// resource, so it loads only when given [`natives`].
const PLUGIN_WAT: &str = r#"(component
    (import "wasmcloud:secrets/store@2.1.0" (instance
        (export "secret" (type (sub resource)))))
    (core module $m (func (export "ping")))
    (core instance $m (instantiate $m))
    (func $ping (canon lift (core func $m "ping")))
    (instance $api (export "ping" (func $ping)))
    (export "acme:kv/store@0.1.0" (instance $api)))"#;

/// [`PLUGIN_WAT`] on disk, for as long as the returned file is held.
fn plugin_file() -> Result<tempfile::NamedTempFile> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), wat::parse_str(PLUGIN_WAT)?)?;
    Ok(file)
}

/// The natives that [`PLUGIN_WAT`] links.
fn natives() -> HashMap<&'static str, Arc<dyn HostPlugin>> {
    let secrets: Arc<dyn HostPlugin> = Arc::new(WasmcloudSecrets::new());
    HashMap::from([(secrets.id(), secrets)])
}

#[tokio::test]
async fn loads_component_plugin_from_file() -> Result<()> {
    let engine = Engine::builder().build()?;
    let file = plugin_file()?;
    let spec = ComponentPluginSpec::from_plugin_source(
        "acme-kv-plugin",
        ComponentSource::File(file.path().into()),
    );

    let plugin = load_component_plugin(
        &spec,
        &engine,
        OciConfig::default(),
        &natives(),
        None,
        None,
        None,
    )
    .await?;

    assert_eq!(plugin.id(), "acme-kv-plugin");
    let world = plugin.world();
    assert!(
        world
            .imports
            .iter()
            .any(|i| i.namespace == "acme" && i.package == "kv"),
        "expected the plugin's derived world to advertise acme:kv, got {world:?}"
    );
    Ok(())
}

/// The loader hands the plugin the natives it was given and no others.
#[tokio::test]
async fn a_plugin_missing_its_native_fails_to_load() -> Result<()> {
    let engine = Engine::builder().build()?;
    let file = plugin_file()?;
    let spec = ComponentPluginSpec::from_plugin_source(
        "acme-kv-plugin",
        ComponentSource::File(file.path().into()),
    );

    let err = load_component_plugin(
        &spec,
        &engine,
        OciConfig::default(),
        &HashMap::new(),
        None,
        None,
        None,
    )
    .await
    .err()
    .expect("a plugin whose native is missing should fail to load");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("not available on this host") && msg.contains("secrets"),
        "expected the error to name the missing import, got: {msg}"
    );
    Ok(())
}

/// An image reference is pulled, with the loader's own [`OciConfig`], and the
/// component inside it is what loads.
#[tokio::test]
async fn loads_component_plugin_from_oci() -> Result<()> {
    wash_runtime::init_crypto();
    let registry = Registry::start().await;
    *registry.image.write().unwrap() = Image::new(PLUGIN_WAT);

    let engine = Engine::builder().build()?;
    let spec = ComponentPluginSpec::from_plugin_source(
        "acme-kv-plugin",
        ComponentSource::Oci {
            image: registry.reference(),
            pull_policy: OciPullPolicy::Always,
        },
    );
    let cache = tempfile::tempdir()?;
    let oci_config = OciConfig {
        // The registry speaks plain HTTP and refuses anonymous pulls.
        insecure: true,
        credentials: Some(("user".into(), "secret".into())),
        cache_dir: Some(cache.path().to_owned()),
        ..OciConfig::default()
    };

    let plugin =
        load_component_plugin(&spec, &engine, oci_config, &natives(), None, None, None).await?;

    assert_eq!(plugin.id(), "acme-kv-plugin");
    let world = plugin.world();
    assert!(
        world
            .imports
            .iter()
            .any(|i| i.namespace == "acme" && i.package == "kv"),
        "expected acme:kv in the OCI-pulled plugin's world, got {world:?}"
    );
    Ok(())
}

#[tokio::test]
async fn rejects_digest_pin_on_file_source() {
    let engine = Engine::builder().build().unwrap();
    let file = plugin_file().unwrap();
    let mut spec = ComponentPluginSpec::from_plugin_source(
        "acme-kv-plugin",
        ComponentSource::File(file.path().into()),
    );
    spec.expected_digest = Some("sha256:deadbeef".into());

    let err = load_component_plugin(
        &spec,
        &engine,
        OciConfig::default(),
        &HashMap::new(),
        None,
        None,
        None,
    )
    .await
    .err()
    .expect("digest pin on a file source should fail to load");
    assert!(
        format!("{err:#}").contains("digest pinning"),
        "expected a digest-pinning error, got: {err:#}"
    );
}

#[tokio::test]
async fn missing_file_errors_with_id_and_context() {
    let engine = Engine::builder().build().unwrap();
    let spec = ComponentPluginSpec::from_plugin_source(
        "ghost",
        ComponentSource::File("/nonexistent/does-not-exist.wasm".into()),
    );

    let err = load_component_plugin(
        &spec,
        &engine,
        OciConfig::default(),
        &HashMap::new(),
        None,
        None,
        None,
    )
    .await
    .err()
    .expect("a missing file should fail to load");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("ghost") && msg.contains("failed to read"),
        "expected the error to name the plugin and the read failure, got: {msg}"
    );
}
