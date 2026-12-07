use super::*;

const SHARED_TYPES: &str = r#"
    (type $text string)
    (import "example:shared/records@1.2.3" (instance
        (export "text" (type (eq $text)))
        (type $message (record (field "value" string)))
        (export "message" (type (eq $message)))
    ))
    (import "example:shared/tags@1.2.3" (instance
        (type $tags (list string))
        (export "tags" (type (eq $tags)))
    ))
"#;

fn fixture(imports: &str) -> anyhow::Result<Vec<u8>> {
    Ok(wat::parse_str(format!(
        r#"(component
            {imports}
            (core module $m (func (export "ping")))
            (core instance $i (instantiate $m))
            (func $ping (canon lift (core func $i "ping")))
            (instance $api (export "ping" (func $ping)))
            (export "example:plugin/service@1.0.0" (instance $api))
        )"#
    ))?)
}

fn imports(workload_calls: bool) -> String {
    let calls = if workload_calls {
        r#"(import "wasmcloud:host/workload-call@0.1.6" (instance))"#
    } else {
        ""
    };
    format!("{SHARED_TYPES} {calls}")
}

struct RefusingSharedTypes;

#[async_trait::async_trait]
impl HostPlugin for RefusingSharedTypes {
    fn id(&self) -> &'static str {
        "refusing-shared-types"
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            imports: std::collections::HashSet::from([WitInterface::from(
                "example:shared/records,tags@1.2.0",
            )]),
            exports: Default::default(),
        }
    }

    fn claims(&self, _interface: &WitInterface) -> bool {
        false
    }
}

#[tokio::test]
async fn shared_types_load_without_a_native_provider() -> anyhow::Result<()> {
    for workload_calls in [false, true] {
        let wasm = fixture(&imports(workload_calls))?;
        let plugin = ComponentHostPlugin::builder()
            .id("shared-types")
            .wasm(&wasm)
            .engine(Engine::builder().with_pooling_allocator(false).build()?)
            .build()
            .await?;
        let world = plugin.world();
        assert!(world.imports.iter().all(|i| i.package != "shared"));
        assert!(world.imports.iter().any(|i| i.package == "plugin"));
    }
    Ok(())
}

#[tokio::test]
async fn shared_types_do_not_depend_on_native_claims() -> anyhow::Result<()> {
    for workload_calls in [true, false] {
        let wasm = fixture(&imports(workload_calls))?;
        let native: Arc<dyn HostPlugin> = Arc::new(RefusingSharedTypes);
        let plugin = ComponentHostPlugin::builder()
            .id("shared-types-with-native")
            .wasm(&wasm)
            .engine(Engine::builder().with_pooling_allocator(false).build()?)
            .native_plugins(HashMap::from([(native.id(), native)]))
            .build()
            .await?;
        assert!(plugin.world().imports.iter().all(|i| i.package != "shared"));
    }
    Ok(())
}

struct CompatibleSharedApi;

#[async_trait::async_trait]
impl HostPlugin for CompatibleSharedApi {
    fn id(&self) -> &'static str {
        "compatible-shared-api"
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            imports: std::collections::HashSet::from([WitInterface::from(
                "example:shared/api@1.2.0",
            )]),
            exports: Default::default(),
        }
    }

    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        item.linker()?
            .instance("example:shared/api@1.2.0")?
            .func_wrap("read", |_, (): ()| Ok(()))?;
        Ok(())
    }
}

#[tokio::test]
async fn shared_types_do_not_shadow_a_compatible_native_provider() -> anyhow::Result<()> {
    // Neither import exactly matches the native's version. Registering an
    // empty instance for 1.2.3 would make it the preferred compatible match
    // for the 1.2.2 import, hiding the native's `read` function.
    for workload_calls in [false, true] {
        let wasm = fixture(&format!(
            r#"{}
            (import "example:shared/api@1.2.3" (instance
                (type $text string) (export "text" (type (eq $text)))))
            (import "example:shared/api@1.2.2" (instance
                (export "read" (func))))
            "#,
            imports(workload_calls)
        ))?;
        let native: Arc<dyn HostPlugin> = Arc::new(CompatibleSharedApi);
        ComponentHostPlugin::builder()
            .id("shared-types-with-compatible-native")
            .wasm(&wasm)
            .engine(Engine::builder().with_pooling_allocator(false).build()?)
            .native_plugins(HashMap::from([(native.id(), native)]))
            .build()
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_types_do_not_satisfy_capability_imports() -> anyhow::Result<()> {
    for (name, import) in [
        (
            "calls",
            r#"(import "example:shared/calls@1.2.3" (instance
            (export "read" (func))))"#,
        ),
        (
            "handles",
            r#"(import "example:shared/handles@1.2.3" (instance
            (export "handle" (type (sub resource)))))"#,
        ),
        (
            "mixed",
            r#"(import "example:shared/mixed@1.2.3" (instance
            (type $text string) (export "text" (type (eq $text)))
            (export "read" (func))))"#,
        ),
        (
            "marker",
            r#"(import "example:shared/marker@1.2.3" (instance))"#,
        ),
    ] {
        let wasm = fixture(&format!("{SHARED_TYPES} {import}"))?;
        let result = ComponentHostPlugin::builder()
            .id("needs-provider")
            .wasm(&wasm)
            .engine(Engine::builder().with_pooling_allocator(false).build()?)
            .build()
            .await;
        let error = format!(
            "{:#}",
            result.err().context("a capability needs a provider")?
        );
        // The host lists unmatched imports by their `Debug` form,
        // which quotes each interface name.
        assert!(error.contains("not available on this host"), "{error}");
        assert!(error.contains(&format!("\"{name}\"")), "{error}");
    }
    Ok(())
}

/// A label changes how an import is routed, not what it needs:
/// a type-only import under an `(implements ..)` label needs no provider,
/// and is not refused as a workload callback with no label to route by.
#[cfg(feature = "wasm_component_model_implements")]
#[tokio::test]
async fn labelled_shared_types_load_without_a_native_provider() -> anyhow::Result<()> {
    for workload_calls in [false, true] {
        let wasm = fixture(&format!(
            r#"{}
            (import "audit-records" (implements "example:shared/records@1.2.3") (instance
                (type $text string) (export "text" (type (eq $text)))))
            "#,
            imports(workload_calls)
        ))?;
        let plugin = ComponentHostPlugin::builder()
            .id("labelled-shared-types")
            .wasm(&wasm)
            .engine(Engine::builder().with_pooling_allocator(false).build()?)
            .build()
            .await?;
        assert!(plugin.world().imports.iter().all(|i| i.package != "shared"));
    }
    Ok(())
}

#[tokio::test]
async fn shared_types_do_not_make_a_plugin_workload_facing() -> anyhow::Result<()> {
    let wasm = wat::parse_str(format!("(component {})", imports(true)))?;
    let result = ComponentHostPlugin::builder()
        .id("types-only")
        .wasm(&wasm)
        .engine(Engine::builder().with_pooling_allocator(false).build()?)
        .build()
        .await;
    let error = result
        .err()
        .context("a plugin needs a capability or callback")?;
    assert!(
        error
            .to_string()
            .contains("exports no capability functions")
    );
    Ok(())
}

/// Shared types are not credential-bearing operations, so a plain type import
/// can coexist with operator-declared named bindings in the same package.
#[tokio::test]
async fn plain_shared_types_link_with_only_named_bindings() -> anyhow::Result<()> {
    let engine = Engine::builder().with_pooling_allocator(false).build()?;
    let wasm = wat::parse_str(
        r#"(component
        (core module $m (func (export "ping")))
        (core instance $i (instantiate $m))
        (func $ping (canon lift (core func $i "ping")))
        (instance $api (export "ping" (func $ping)))
        (export "example:plugin/service@1.0.0" (instance $api))
        (type $text string)
        (instance $records (export "text" (type $text)))
        (export "example:shared/records@1.2.3" (instance $records))
    )"#,
    )?;
    let plugin = ComponentHostPlugin::builder()
        .id("shared-type-exporter")
        .wasm(&wasm)
        .engine(engine.clone())
        .build()
        .await?;
    let caller = wasmtime::component::Component::new(
        engine.inner(),
        wat::parse_str(
            r#"(component
            (type $text string)
            (import "example:shared/records@1.2.3" (instance
                (export "text" (type (eq $text)))))
        )"#,
        )?,
    )?;
    let linker = Linker::new(engine.inner());
    let mut component = WorkloadComponent::new(
        "workload",
        "workload",
        "test",
        "caller",
        caller,
        linker,
        Vec::new(),
        LocalResources::default(),
        Arc::new(std::sync::Mutex::new(loopback::Network::default())),
        InstancePolicy::Ephemeral,
    );
    let mut named = WitInterface::from("example:shared/records@1.2.3");
    named.name = Some("database".into());
    let declared = std::collections::HashSet::from([named]);
    plugin.wire_workload_item(
        &mut WorkloadItem::Component(&mut component),
        WitInterfaces::new(&declared),
    )?;
    component.pre_instantiate()?;
    Ok(())
}

fn streaming_fixture(payload: &str) -> anyhow::Result<Vec<u8>> {
    Ok(wat::parse_str(format!(
        r#"(component
            (core module $m (func (export "f") (result i32) unreachable))
            (core instance $i (instantiate $m))
            (type $f (func (result (stream {payload}))))
            (func $f (type $f) (canon lift (core func $i "f")))
            (instance $api (export "f" (func $f)))
            (export "example:plugin/service@1.0.0" (instance $api))
        )"#
    ))?)
}

async fn load_streaming(engine: Engine, payload: &str) -> anyhow::Result<ComponentHostPlugin> {
    ComponentHostPlugin::builder()
        .id("streaming")
        .wasm(&streaming_fixture(payload)?)
        .engine(engine)
        .build()
        .await
}

#[tokio::test]
async fn an_unregistered_export_stream_payload_fails_the_load() -> anyhow::Result<()> {
    let engine = Engine::builder().with_pooling_allocator(false).build()?;
    let Err(error) = load_streaming(engine, "(list u8)").await else {
        panic!("a stream<list<u8>> export loaded without a registered payload");
    };
    assert!(
        format!("{error:#}").contains("Engine::stream_payloads().register"),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn built_in_and_registered_export_stream_payloads_load() -> anyhow::Result<()> {
    let engine = Engine::builder().with_pooling_allocator(false).build()?;
    load_streaming(engine.clone(), "u32").await?;

    let component = Component::new(engine.inner(), streaming_fixture("(list u8)")?)?;
    let payload =
        component
            .component_type()
            .exports(engine.inner())
            .find_map(|(_, item)| match item.ty {
                ComponentItem::ComponentInstance(instance) => instance
                    .exports(engine.inner())
                    .find_map(|(_, item)| match item.ty {
                        ComponentItem::ComponentFunc(func) => func.results().next(),
                        _ => None,
                    }),
                _ => None,
            });
    let Some(Type::Stream(stream)) = payload else {
        panic!("the fixture exports no stream");
    };
    engine
        .stream_payloads()
        .register::<Vec<u8>>(stream.ty().expect("stream payload"))?;
    load_streaming(engine, "(list u8)").await?;
    Ok(())
}
