//! The optional `wasmcloud:host/secret-source` export: a host component plugin
//! answering the host's own request for secrets that feed another plugin's
//! bindings (a plugin-backed `secrets:` catalog entry).
//!
//! The host calls it, never a workload, so it is reserved like the lifecycle
//! export and kept apart from any workload-facing secrets interface the plugin
//! serves. The call runs as [`CallerIdentity::Host`], and the `request` record
//! names the consuming binding and the workload (and verified owner) whose bind
//! needs the values.
//!
//! [`CallerIdentity::Host`]: crate::engine::ctx::CallerIdentity::Host

use std::collections::{BTreeMap, btree_map};
use std::sync::Arc;

use anyhow::Context as _;
use async_trait::async_trait;
use wasmtime::component::types::Type;
use wasmtime::component::{Accessor, Instance, TypedFunc};
use wasmtime::{AsContextMut as _, Store};

use crate::engine::abandon::{AbandonFlag, DispatchedCall};
use crate::engine::ctx::{CallerIdentity, SharedCtx};
use crate::host::job_registry::JobGuard;
use crate::host::trigger_service::{CapabilityJob, SecretSourceCall, SecretSourceReply};
use crate::plugin::{HostSecretSource, SecretKey, SecretRequest, SecretSourceError, SecretValue};

use super::{ComponentHostPluginState, ExportedInterface};

mod bindings {
    crate::wasmtime::component::bindgen!({
        world: "wasmcloud:host/secret-source-provider",
        exports: { default: async },
    });
    pub(super) use exports::wasmcloud::host::secret_source::*;
    pub(super) use wasmcloud::host::types::WorkloadOwner;
}

/// Interface name of the export, matched by name for the same reason as
/// [`super::HOST_LIFECYCLE_EXPORT`].
pub(super) const HOST_SECRET_SOURCE_EXPORT: &str = "secret-source";
const RESOLVE: &str = "resolve";

type ResolveResult = Result<Vec<(String, bindings::SecretValue)>, bindings::SourceError>;

/// The typed `resolve` of a plugin's `secret-source` export.
#[derive(Clone, Copy)]
pub(crate) struct SecretSourceResolve(TypedFunc<(bindings::Request,), (ResolveResult,)>);

/// Check `resolve` against the published WIT at registration, so a plugin
/// built against another `request` or `source-error` shape fails host start
/// rather than every incarnation's prepare. Mirrors the record field and
/// variant case names and order that [`secret_source_resolve`] typechecks.
pub(super) fn check_secret_source_export(
    id: &str,
    export: &ExportedInterface,
) -> anyhow::Result<()> {
    let resolve = export
        .funcs
        .iter()
        .find(|f| f.name.as_ref() == RESOLVE)
        .with_context(|| {
            format!("host component plugin '{id}' secret-source export is missing {RESOLVE}")
        })?;
    anyhow::ensure!(
        resolve.is_async
            && matches!(resolve.param_tys.as_ref(), [request] if is_request(request))
            && matches!(resolve.result_tys.as_ref(), [result] if is_resolve_result(result)),
        "host component plugin '{id}' {RESOLVE} does not match wasmcloud:host/secret-source: \
         expected `async func(request: request) -> result<list<tuple<secret-key, \
         secret-value>>, source-error>`"
    );
    Ok(())
}

/// `record request { consumer: consumer, workload: workload, keys: list<string> }`
fn is_request(ty: &Type) -> bool {
    let Type::Record(record) = ty else {
        return false;
    };
    let fields: Vec<_> = record.fields().map(|f| (f.name, f.ty)).collect();
    matches!(
        fields.as_slice(),
        [("consumer", consumer), ("workload", workload), ("keys", Type::List(keys))]
            if is_consumer(consumer) && is_workload(workload) && matches!(keys.ty(), Type::String)
    )
}

/// `record consumer { plugin: string, binding: option<string> }`
fn is_consumer(ty: &Type) -> bool {
    let Type::Record(record) = ty else {
        return false;
    };
    let fields: Vec<_> = record.fields().map(|f| (f.name, f.ty)).collect();
    matches!(
        fields.as_slice(),
        [("plugin", Type::String), ("binding", Type::Option(binding))]
            if matches!(binding.ty(), Type::String)
    )
}

/// `record workload { id: string, name: string, namespace: string, owner: option<workload-owner> }`
fn is_workload(ty: &Type) -> bool {
    let Type::Record(record) = ty else {
        return false;
    };
    let fields: Vec<_> = record.fields().map(|f| (f.name, f.ty)).collect();
    matches!(
        fields.as_slice(),
        [
            ("id", Type::String),
            ("name", Type::String),
            ("namespace", Type::String),
            ("owner", Type::Option(owner)),
        ] if is_owner(&owner.ty())
    )
}

/// `record workload-owner { namespace: string, kind: string, name: string, uid: string }`
fn is_owner(ty: &Type) -> bool {
    let Type::Record(record) = ty else {
        return false;
    };
    let fields: Vec<_> = record.fields().map(|f| (f.name, f.ty)).collect();
    matches!(
        fields.as_slice(),
        [
            ("namespace", Type::String),
            ("kind", Type::String),
            ("name", Type::String),
            ("uid", Type::String),
        ]
    )
}

/// `variant secret-value { string(string), bytes(list<u8>) }`
fn is_secret_value(ty: &Type) -> bool {
    let Type::Variant(variant) = ty else {
        return false;
    };
    let cases: Vec<_> = variant.cases().map(|c| (c.name, c.ty)).collect();
    matches!(
        cases.as_slice(),
        [("string", Some(Type::String)), ("bytes", Some(Type::List(bytes)))]
            if matches!(bytes.ty(), Type::U8)
    )
}

/// `result<list<tuple<string, secret-value>>, source-error>`
fn is_resolve_result(ty: &Type) -> bool {
    let Type::Result(result) = ty else {
        return false;
    };
    let ok = match result.ok() {
        Some(Type::List(list)) => match list.ty() {
            Type::Tuple(pair) => {
                let types: Vec<_> = pair.types().collect();
                matches!(types.as_slice(), [Type::String, value] if is_secret_value(value))
            }
            _ => false,
        },
        _ => false,
    };
    let err = match result.err() {
        Some(Type::Variant(variant)) => {
            let cases: Vec<_> = variant.cases().map(|c| (c.name, c.ty)).collect();
            let optional_text = |ty: &Option<Type>| matches!(ty, Some(Type::Option(o)) if matches!(o.ty(), Type::String));
            match cases.as_slice() {
                [
                    ("not-found", Some(Type::List(keys))),
                    ("access-denied", denied),
                    ("unavailable", unavailable),
                    ("other", other),
                ] => {
                    matches!(keys.ty(), Type::String)
                        && optional_text(denied)
                        && optional_text(unavailable)
                        && optional_text(other)
                }
                _ => false,
            }
        }
        _ => false,
    };
    ok && err
}

/// The typed `resolve` of the plugin's `interface` export.
///
/// # Errors
///
/// The export is missing, or its types differ from the published WIT.
pub(crate) fn secret_source_resolve(
    store: &mut Store<SharedCtx>,
    instance: &Instance,
    interface: &str,
) -> anyhow::Result<SecretSourceResolve> {
    let iface = instance
        .get_export_index(&mut *store, None, interface)
        .with_context(|| format!("plugin is missing {interface} export"))?;
    let func = instance
        .get_export_index(&mut *store, Some(&iface), RESOLVE)
        .with_context(|| format!("{interface} is missing {RESOLVE}"))?;
    instance
        .get_typed_func(&mut *store, func)
        .map(SecretSourceResolve)
        .map_err(anyhow::Error::from)
        .with_context(|| {
            format!("{interface}#{RESOLVE} does not match wasmcloud:host/secret-source")
        })
}

/// How a `resolve` call on the shared plugin instance failed.
pub(crate) enum ResolveFailed {
    /// The call never started, for a reason that is about this resolve alone.
    Start(wasmtime::Error),
    /// The guest trapped starting or running the call, so the plugin's store
    /// may not be enterable again.
    Trapped(wasmtime::Error),
}

impl SecretSourceResolve {
    /// Call `resolve` with `request` on the shared plugin instance, as the
    /// host, until it answers or `abandoned` gives up on it.
    pub(crate) async fn call(
        self,
        accessor: &Accessor<SharedCtx>,
        request: SecretRequest,
        job_guard: &mut JobGuard,
        abandoned: Arc<AbandonFlag>,
    ) -> Result<SecretSourceReply, ResolveFailed> {
        let SecretRequest {
            consumer,
            workload,
            keys,
        } = request;
        let owner = workload.owner.map(|owner| bindings::WorkloadOwner {
            namespace: workload.namespace.clone(),
            kind: owner.kind().to_string(),
            name: owner.name().to_string(),
            uid: owner.uid().to_string(),
        });
        let request = bindings::Request {
            consumer: bindings::Consumer {
                plugin: consumer.plugin.into_string(),
                binding: consumer.binding.map(|b| b.into_string()),
            },
            workload: bindings::Workload {
                id: workload.id,
                name: workload.name,
                namespace: workload.namespace,
                owner,
            },
            keys: keys.into_iter().map(|k| k.into_string()).collect(),
        };

        let calls = accessor.with(|mut access| {
            crate::engine::abandon::rearm_for_call(&mut access);
            Arc::clone(&access.get().abandoned)
        });
        let call = accessor
            .with(|mut access| {
                self.0
                    .start_call_concurrent(access.as_context_mut(), (request,))
            })
            .map_err(|e| {
                if crate::host::trigger_service::start_trapped(&e) {
                    ResolveFailed::Trapped(e.context("secret-source resolve failed to start"))
                } else {
                    ResolveFailed::Start(e)
                }
            })?;
        // Bound as the host, so no call it makes is attributed to a workload.
        job_guard.set_task(call.group(), CallerIdentity::Host);
        let (answer,) = crate::engine::abandon::watch_until_abandoned(
            &calls,
            abandoned,
            self.0.finish_call_concurrent(accessor, call),
        )
        .await
        .map_err(|e| ResolveFailed::Trapped(e.context("secret-source resolve trapped")))?;

        Ok(answer
            .map(|pairs| {
                pairs
                    .into_iter()
                    .map(|(key, value)| {
                        let value = match value {
                            bindings::SecretValue::String(text) => SecretValue::new(text),
                            bindings::SecretValue::Bytes(bytes) => SecretValue::from_bytes(bytes),
                        };
                        (key, value)
                    })
                    .collect()
            })
            .map_err(|error| match error {
                bindings::SourceError::NotFound(keys) => {
                    SecretSourceError::NotFound(keys.into_iter().map(SecretKey::from).collect())
                }
                bindings::SourceError::AccessDenied(detail) => {
                    SecretSourceError::AccessDenied(detail)
                }
                bindings::SourceError::Unavailable(detail) => {
                    SecretSourceError::Unavailable(detail)
                }
                bindings::SourceError::Other(detail) => SecretSourceError::Other(detail),
            }))
    }
}

/// [`HostSecretSource`] over a component plugin's `secret-source` export.
pub(super) struct ComponentSecretSource {
    pub(super) state: Arc<ComponentHostPluginState>,
}

#[async_trait]
impl HostSecretSource for ComponentSecretSource {
    async fn resolve(
        &self,
        request: SecretRequest,
    ) -> Result<BTreeMap<SecretKey, SecretValue>, SecretSourceError> {
        let state = &self.state;
        let failed = |msg: String| SecretSourceError::Call(anyhow::anyhow!(msg));
        let sender = state.sender().ok_or_else(|| {
            failed(format!(
                "host component plugin '{}' is not running",
                state.id
            ))
        })?;
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        let call = DispatchedCall::new("secret-source (plugin)", state.lifecycle_timeout());
        let job = CapabilityJob::SecretSource(SecretSourceCall {
            request,
            reply,
            abandoned: call.flag(),
        });
        tokio::time::timeout(state.lifecycle_timeout(), sender.send(job))
            .await
            .map_err(|_| {
                failed(format!(
                    "host component plugin '{}' channel send timed out",
                    state.id
                ))
            })?
            .map_err(|_| {
                failed(format!(
                    "host component plugin '{}' channel closed",
                    state.id
                ))
            })?;
        let pairs = match call.await_reply(reply_rx).await {
            Some(Ok(reply)) => reply.map_err(|e| {
                SecretSourceError::Call(
                    anyhow::Error::from(e).context(format!("plugin '{}'", state.id)),
                )
            })??,
            Some(Err(_)) => {
                return Err(failed(format!(
                    "host component plugin '{}' dropped the secret-source reply",
                    state.id
                )));
            }
            None => {
                return Err(failed(format!(
                    "secret-source call to host component plugin '{}' timed out",
                    state.id
                )));
            }
        };
        let mut answer = BTreeMap::new();
        for (key, value) in pairs {
            match answer.entry(SecretKey::from(key)) {
                btree_map::Entry::Vacant(slot) => {
                    slot.insert(value);
                }
                btree_map::Entry::Occupied(slot) => {
                    return Err(SecretSourceError::InvalidAnswer(format!(
                        "answered `{}` more than once",
                        slot.key()
                    )));
                }
            }
        }
        Ok(answer)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::engine::Engine;
    use crate::host::job_registry::JobRegistry;
    use crate::host::trigger_service::{CliRunError, Ingress, run_trigger_driver};

    const INTERFACE: &str = "wasmcloud:host/secret-source@0.1.7";

    /// A plugin exporting a `secret-source` whose `resolve` traps.
    const TRAPPING_SOURCE: &str = r#"(component
        (type $consumer (record (field "plugin" string) (field "binding" (option string))))
        (type $owner (record (field "namespace" string) (field "kind" string)
            (field "name" string) (field "uid" string)))
        (type $workload (record (field "id" string) (field "name" string)
            (field "namespace" string) (field "owner" (option $owner))))
        (type $request (record (field "consumer" $consumer) (field "workload" $workload)
            (field "keys" (list string))))
        (type $secret-value (variant (case "string" string) (case "bytes" (list u8))))
        (type $source-error (variant (case "not-found" (list string))
            (case "access-denied" (option string)) (case "unavailable" (option string))
            (case "other" (option string))))
        (core module $m
            (memory (export "memory") 1)
            (func (export "resolve") (param i32) (result i32) unreachable)
            (func (export "realloc") (param i32 i32 i32 i32) (result i32) unreachable)
            (func (export "callback") (param i32 i32 i32) (result i32) unreachable))
        (core instance $m (instantiate $m))
        (alias core export $m "memory" (core memory $memory))
        (alias core export $m "realloc" (core func $realloc))
        (func $resolve async (param "request" $request)
            (result (result (list (tuple string $secret-value)) (error $source-error)))
            (canon lift (core func $m "resolve") async (memory $memory) (realloc $realloc)
                (callback (core func $m "callback"))))
        (instance $source
            (export "workload-owner" (type $owner))
            (export "consumer" (type $consumer)) (export "workload" (type $workload))
            (export "request" (type $request)) (export "secret-value" (type $secret-value))
            (export "source-error" (type $source-error)) (export "resolve" (func $resolve)))
        (export "wasmcloud:host/secret-source@0.1.7" (instance $source)))"#;

    /// A pre-0.1.7 `secret-source` whose `workload` record omits `owner`.
    const LEGACY_SOURCE: &str = r#"(component
        (type $consumer (record (field "plugin" string) (field "binding" (option string))))
        (type $workload (record (field "id" string) (field "name" string)
            (field "namespace" string)))
        (type $request (record (field "consumer" $consumer) (field "workload" $workload)
            (field "keys" (list string))))
        (type $secret-value (variant (case "string" string) (case "bytes" (list u8))))
        (type $source-error (variant (case "not-found" (list string))
            (case "access-denied" (option string)) (case "unavailable" (option string))
            (case "other" (option string))))
        (core module $m
            (memory (export "memory") 1)
            (func (export "resolve")
                (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)
                unreachable)
            (func (export "realloc") (param i32 i32 i32 i32) (result i32) unreachable)
            (func (export "callback") (param i32 i32 i32) (result i32) unreachable))
        (core instance $m (instantiate $m))
        (alias core export $m "memory" (core memory $memory))
        (alias core export $m "realloc" (core func $realloc))
        (func $resolve async (param "request" $request)
            (result (result (list (tuple string $secret-value)) (error $source-error)))
            (canon lift (core func $m "resolve") async (memory $memory) (realloc $realloc)
                (callback (core func $m "callback"))))
        (instance $source
            (export "consumer" (type $consumer)) (export "workload" (type $workload))
            (export "request" (type $request)) (export "secret-value" (type $secret-value))
            (export "source-error" (type $source-error)) (export "resolve" (func $resolve)))
        (export "wasmcloud:host/secret-source@0.1.6" (instance $source)))"#;

    /// A trap ends the plugin's store with the resolve's task still on it, so
    /// the resolve is answered with the fault rather than its reply being
    /// dropped. One plugin store serves every workload, so the answer keeps the
    /// trap's cause to the host log.
    #[tokio::test]
    async fn a_plugin_fault_answers_an_in_flight_resolve() -> anyhow::Result<()> {
        let runtime = crate::engine::Engine::builder()
            .with_pooling_allocator(false)
            .build()?;
        let engine = runtime.inner();
        let component =
            wasmtime::component::Component::new(engine, wat::parse_str(TRAPPING_SOURCE)?)?;
        let pre =
            wasmtime::component::Linker::<SharedCtx>::new(engine).instantiate_pre(&component)?;
        let data = SharedCtx::new(crate::engine::ctx::Ctx::builder("plugin", "plugin").build());
        let mut store = Store::new(engine, data);

        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        let call = DispatchedCall::new("in-flight resolve", std::time::Duration::from_secs(5));
        tx.send(CapabilityJob::SecretSource(SecretSourceCall {
            request: SecretRequest {
                consumer: crate::plugin::SecretConsumer {
                    plugin: "consumer".into(),
                    binding: None,
                },
                workload: crate::plugin::RequestingWorkload {
                    owner: None,
                    id: "workload".into(),
                    name: "workload".into(),
                    namespace: "test".into(),
                },
                keys: vec!["key".into()],
            },
            reply,
            abandoned: call.flag(),
        }))
        .await
        .map_err(|_| anyhow::anyhow!("the channel must take the resolve"))?;
        let ingress = Ingress::Capability {
            funcs: vec![],
            rx,
            registry: JobRegistry::new(),
            replay: vec![],
            secret_source: Some(INTERFACE.into()),
        };
        let driven = run_trigger_driver(&mut store, &pre, vec![ingress], CliRunError::Logged);
        let fault = tokio::time::timeout(std::time::Duration::from_secs(10), driven)
            .await?
            .expect_err("the resolve must trap");
        assert!(format!("{fault:#}").contains("unreachable"), "{fault:#}");

        // Bounded, because `store` is still alive here: an unanswered resolve
        // would leave its sender on it, and this would wait forever.
        let answered = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx)
            .await
            .map_err(|_| anyhow::anyhow!("the in-flight resolve was never answered"))?;
        let error = match answered {
            Ok(Ok(_)) => anyhow::bail!("a trapping resolve must not answer"),
            Ok(Err(error)) => format!("{error:#}"),
            Err(_) => anyhow::bail!("the in-flight resolve's reply was dropped"),
        };
        assert!(error.contains("host component plugin faulted"), "{error}");
        assert!(!error.contains("unreachable"), "{error}");
        drop(tx);
        Ok(())
    }

    /// `secret-source@0.1.7` passes the shape check; a pre-0.1.7 export
    /// without `workload.owner` is refused at registration.
    #[tokio::test]
    async fn an_export_must_include_workload_owner() {
        let engine = Engine::builder().build().unwrap();
        let path = format!(
            "{}/tests/wasm/secret_source_plugin.wasm",
            env!("CARGO_MANIFEST_DIR")
        );
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {path}: {e}"));
        let (component, _) = engine.prepare_host_component(&bytes).await.unwrap();
        let exports: Vec<_> = super::super::introspect_exports(&component)
            .unwrap()
            .into_iter()
            .filter(|e| e.wit.interfaces.contains(HOST_SECRET_SOURCE_EXPORT))
            .collect();
        assert!(matches!(exports.as_slice(), [e] if e.name.ends_with("@0.1.7")));
        check_secret_source_export("test", &exports[0])
            .unwrap_or_else(|e| panic!("{}: {e:#}", exports[0].name));

        let legacy_bytes = wat::parse_str(LEGACY_SOURCE).unwrap();
        let (legacy, _) = engine.prepare_host_component(&legacy_bytes).await.unwrap();
        let legacy_exports: Vec<_> = super::super::introspect_exports(&legacy)
            .unwrap()
            .into_iter()
            .filter(|e| e.wit.interfaces.contains(HOST_SECRET_SOURCE_EXPORT))
            .collect();
        assert_eq!(legacy_exports.len(), 1);
        let err = check_secret_source_export("test", &legacy_exports[0]).unwrap_err();
        assert!(format!("{err:#}").contains("does not match"), "{err:#}");
    }
}
