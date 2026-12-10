//! # The `wasmcloud:credential-broker` and `wasmcloud:crypto` interfaces
//!
//! Effects performed with a credential the guest is never handed. A component
//! imports `http-client`, `signer` or `verifier` once per credential, under a label
//! (`import github: wasmcloud:credential-broker/http-client@0.1.0;`), and a [`BrokerPolicy`]
//! decides at bind which credential, if any, stands behind each label. A label
//! with nothing behind it fails the bind, so there is no name a guest can
//! forge at run time.
//!
//! This is the managed class: a component that imports the broker has no
//! network of its own. Its own linker redefines `wasi:http` egress and every
//! `wasi:sockets` interface to reach nothing: requests are refused and sockets
//! allow no address, not even the workload's virtual network. The view is
//! fixed at link time, so it holds whichever component the store's active
//! context names, and a library that imports either still links. `wasi:tls`
//! and `wasmcloud:secrets/reveal` are refused at bind, since neither has a useful deny-all form.
//! The only way out with a credential is an operation the binding allows.
//!
//! This is per component: a sibling in the same workload keeps its own
//! network, so a managed component that imports a sibling's export can reach
//! out through it. Conflicting WASI egress overrides are refused on managed items.

mod client;
mod keys;

use std::collections::HashSet;
use std::sync::Arc;

use wasmtime::component::Accessor;

use crate::engine::ctx::{ActiveCtx, SharedCtx, extract_active_ctx};
use crate::engine::workload::WorkloadItem;
use crate::plugin::{HostPlugin, WitInterfaces};
use crate::wit::{WitInterface, WitWorld};

pub use client::{ClientBinding, Presenter};
pub use keys::{SignerKey, VerifierKey};

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit/broker",
        world: "broker",
        imports: { default: async | store | trappable | tracing },
        named_imports: {
            "wasmcloud:credential-broker/http-client": crate::plugin::wasmcloud_broker::BoundClient,
            "wasmcloud:crypto/signer": crate::plugin::wasmcloud_broker::BoundSigner,
            "wasmcloud:crypto/verifier": crate::plugin::wasmcloud_broker::BoundVerifier,
        },
        with: {
            "wasi:http/types@0.3.0": wasmtime_wasi_http::p3::bindings::http::types,
            "wasi:clocks/types@0.3.0": wasmtime_wasi::p3::bindings::clocks::types,
        },
    });
}

use bindings::wasmcloud::credential_broker::types::DeniedReason;
use bindings::wasmcloud::crypto::types::ErrorCode;

pub const WASMCLOUD_BROKER_ID: &str = "wasmcloud-broker";

/// Response header carrying the identifier of the operation's audit record.
pub const AUDIT_ID_HEADER: &str = "wasmcloud-audit-id";

/// The workload component a broker import is bound for, as the host attests
/// it. Nothing here comes from the guest.
#[derive(Clone, Debug)]
pub struct BrokerCaller {
    pub workload_id: Arc<str>,
    pub namespace: Arc<str>,
    /// The controller the workload belongs to, which grants name it by with
    /// `namespace`. A workload the host was told no owner for binds nothing.
    pub owner: crate::types::WorkloadOwner,
    pub component_id: Arc<str>,
    /// The component's name in the manifest, or `None` for the workload's
    /// service.
    pub component_name: Option<Arc<str>>,
}

/// The authority behind broker imports.
///
/// Asked once per labeled import when a component binds. `None` refuses the
/// bind. A binding is fixed for the life of the instance, so revocation lives
/// in what a binding holds: a leased credential that stops being served.
pub trait BrokerPolicy: Send + Sync + 'static {
    fn client(&self, caller: &BrokerCaller, label: &str) -> Option<Arc<ClientBinding>>;

    fn signer(&self, _caller: &BrokerCaller, _label: &str) -> Option<Arc<SignerKey>> {
        None
    }

    fn verifier(&self, _caller: &BrokerCaller, _label: &str) -> Option<Arc<VerifierKey>> {
        None
    }

    /// Every operation, completed or not, for audit. Never carries a
    /// credential, a message or a body. A send is recorded once its request
    /// body has been sent, which may be after the guest has the response.
    fn on_use(&self, _event: &BrokerUse<'_>) {}

    /// The workload is gone, or its start failed after some of its labels
    /// were bound. Forget whatever [`Self::client`], [`Self::signer`] or
    /// [`Self::verifier`] kept for it.
    fn on_unbind(&self, _workload_id: &str) {}
}

/// One broker operation, for audit.
#[derive(Debug)]
pub struct BrokerUse<'a> {
    pub caller: &'a BrokerCaller,
    pub label: &'a str,
    pub audit_id: &'a str,
    pub operation: BrokerOperation<'a>,
    pub outcome: BrokerOutcome<'a>,
}

#[derive(Debug)]
pub enum BrokerOperation<'a> {
    Send {
        method: &'a http::Method,
        authority: &'a str,
        /// Without the query.
        path: &'a str,
    },
    Sign,
    KeyInfo,
    Verify,
}

#[derive(Clone, Copy, Debug)]
pub enum BrokerOutcome<'a> {
    /// The signature or check was produced, or the response head arrived and
    /// the request body was sent in full.
    Completed,
    /// Refused before anything was sent, for this reason.
    Denied(&'a str),
    /// Sent, then failed or was canceled, the request body included; whether
    /// it took effect is unknown.
    Indeterminate(&'a str),
    /// Failed with nothing sent, for a reason that is not a refusal, such as
    /// a connection that could not be made.
    Failed(&'a str),
}

/// What a resolved label carries into its calls.
pub struct Bound<T: ?Sized> {
    caller: Arc<BrokerCaller>,
    label: Arc<str>,
    inner: Arc<T>,
    policy: Arc<dyn BrokerPolicy>,
    /// This binding's own count against the key's limits.
    limits: keys::Limits,
}

impl<T: ?Sized> Bound<T> {
    fn audit(&self, audit_id: &str, operation: BrokerOperation<'_>, outcome: BrokerOutcome<'_>) {
        self.policy.on_use(&BrokerUse {
            caller: &self.caller,
            label: &self.label,
            audit_id,
            operation,
            outcome,
        });
    }
}

type Record<'a> = Box<dyn for<'o> FnOnce(BrokerOutcome<'o>) + Send + 'a>;

/// One operation's audit record, written once: by [`Audit::record`], or as
/// the operation's cancellation outcome if the guest drops the call first.
pub(super) struct Audit<'a> {
    record: Option<Record<'a>>,
    on_cancel: BrokerOutcome<'static>,
}

impl<'a> Audit<'a> {
    pub(super) fn new(
        on_cancel: BrokerOutcome<'static>,
        record: impl for<'o> FnOnce(BrokerOutcome<'o>) + Send + 'a,
    ) -> Self {
        Self {
            record: Some(Box::new(record)),
            on_cancel,
        }
    }

    pub(super) fn record(mut self, outcome: BrokerOutcome<'_>) {
        if let Some(record) = self.record.take() {
            record(outcome);
        }
    }
}

impl Drop for Audit<'_> {
    fn drop(&mut self) {
        if let Some(record) = self.record.take() {
            record(self.on_cancel);
        }
    }
}

pub type BoundClient = Arc<Bound<ClientBinding>>;
pub type BoundSigner = Arc<Bound<SignerKey>>;
pub type BoundVerifier = Arc<Bound<VerifierKey>>;

/// A key operation has no effect outside the host, so anything but a refusal
/// or a result is a plain failure.
fn key_outcome<T>(result: &wasmtime::Result<Result<T, ErrorCode>>) -> BrokerOutcome<'static> {
    match result {
        Ok(Ok(_)) => BrokerOutcome::Completed,
        Ok(Err(ErrorCode::OperationNotAllowed)) => BrokerOutcome::Denied("operation-not-allowed"),
        Ok(Err(ErrorCode::BudgetExceeded)) => BrokerOutcome::Denied("budget-exceeded"),
        Ok(Err(_)) => BrokerOutcome::Failed("the key operation failed"),
        Err(_) => BrokerOutcome::Failed("the key operation trapped"),
    }
}

fn reason_name(reason: &DeniedReason) -> &'static str {
    match reason {
        DeniedReason::NotEntitled => "not-entitled",
        DeniedReason::DestinationNotAllowed => "destination-not-allowed",
        DeniedReason::ResolvedAddressNotAllowed => "resolved-address-not-allowed",
        DeniedReason::OperationNotAllowed => "operation-not-allowed",
        DeniedReason::ReservedHeader => "reserved-header",
        DeniedReason::CredentialUnavailable => "credential-unavailable",
        DeniedReason::BudgetExceeded => "budget-exceeded",
        DeniedReason::NotSupported => "not-supported",
        DeniedReason::Other(_) => "other",
    }
}

/// Imports a managed component is refused outright, since a deny-all version
/// would be no use to it. `None` is the whole package. Its `wasi:http` and
/// `wasi:sockets` imports link to deny-all versions instead.
const BYPASSES: &[(&str, &str, Option<&str>)] = &[
    ("wasi", "tls", None),
    ("wasmcloud", "secrets", Some("reveal")),
];

/// Only operations require a label. The shared types carry no credential.
fn refuse_unlabeled(world: &WitWorld) -> anyhow::Result<()> {
    for import in &world.imports {
        if import.namespace != "wasmcloud" || import.name.is_some() {
            continue;
        }
        let operations: &[&str] = match import.package.as_str() {
            "credential-broker" => &["http-client"],
            "crypto" => &["signer", "verifier"],
            _ => continue,
        };
        if let Some(operation) = operations
            .iter()
            .find(|op| import.interfaces.contains(**op))
        {
            anyhow::bail!(
                "the wasmcloud:{}/{operation} import must be labeled with the credential it uses",
                import.package
            );
        }
    }
    Ok(())
}

fn refuse_bypasses(world: &WitWorld) -> anyhow::Result<()> {
    for import in &world.imports {
        for (namespace, package, interface) in BYPASSES {
            if import.namespace == *namespace
                && import.package == *package
                && interface.is_none_or(|i| import.interfaces.contains(i))
            {
                anyhow::bail!(
                    "a component importing a broker operation cannot also import \
                     `{namespace}:{package}{}`, which would reach out without its binding",
                    interface.map(|i| format!("/{i}")).unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

/// An override binds after the broker and must preserve the item's denied egress.
pub(crate) fn check_overrides(overrides: &WitWorld) -> anyhow::Result<()> {
    for iface in &overrides.imports {
        let conflicts = iface.namespace == "wasi"
            && (iface.package == "sockets"
                || (iface.package == "http"
                    && (iface.interfaces.is_empty()
                        || iface.interfaces.contains("client")
                        || iface.interfaces.contains("outgoing-handler"))));
        anyhow::ensure!(
            !conflicts,
            "WASI override {iface} conflicts with broker-managed egress"
        );
    }
    Ok(())
}

/// Serves the HTTP and crypto imports with credentials a [`BrokerPolicy`]
/// binds per label.
pub struct WasmcloudBroker {
    policy: Arc<dyn BrokerPolicy>,
}

impl WasmcloudBroker {
    pub fn new(policy: Arc<dyn BrokerPolicy>) -> Self {
        Self { policy }
    }

    fn bound<T: ?Sized>(
        &self,
        caller: &Arc<BrokerCaller>,
        label: &str,
        inner: Arc<T>,
        limits: keys::Limits,
    ) -> Arc<Bound<T>> {
        Arc::new(Bound {
            caller: Arc::clone(caller),
            label: label.into(),
            inner,
            policy: Arc::clone(&self.policy),
            limits,
        })
    }
}

#[async_trait::async_trait]
impl HostPlugin for WasmcloudBroker {
    fn id(&self) -> &'static str {
        WASMCLOUD_BROKER_ID
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::from([
                WitInterface::from("wasmcloud:credential-broker/types,http-client@0.1.0"),
                WitInterface::from("wasmcloud:crypto/types,signer,verifier@0.1.0"),
            ]),
            ..Default::default()
        }
    }

    fn supports_named_instances(&self) -> bool {
        true
    }

    /// An unlabeled import names no credential, so it is refused here rather
    /// than offered to another plugin.
    fn defers_unnamed_instances(&self) -> bool {
        false
    }

    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        if !interfaces.contains("wasmcloud", "credential-broker", &[])
            && !interfaces.contains("wasmcloud", "crypto", &[])
        {
            return Ok(());
        }
        let world = item.world();
        refuse_unlabeled(&world)?;
        refuse_bypasses(&world)?;
        crate::engine::ctx::link_denied_egress(item.linker()?)?;

        let Some(owner) = item.workload_owner().cloned() else {
            anyhow::bail!(
                "workload {}/{} imports a credential-broker or crypto interface, but its control \
                 plane named no owner for it, so no broker grant can name it",
                item.workload_namespace(),
                item.workload_name(),
            );
        };
        let caller = Arc::new(BrokerCaller {
            workload_id: item.workload_id().into(),
            namespace: item.workload_namespace().into(),
            owner,
            component_id: item.id().into(),
            component_name: match &*item {
                WorkloadItem::Component(component) => Some(component.name().into()),
                WorkloadItem::Service(_) => None,
            },
        });
        let component = item.component().clone();
        let linker = item.linker()?;
        let unbound = |label: &str| {
            wasmtime::format_err!(
                "no broker credential is bound to `{label}` for workload {}/{}",
                caller.namespace,
                caller.owner
            )
        };

        bindings::wasmcloud::crypto::types::add_to_linker::<_, SharedCtx>(
            linker,
            extract_active_ctx,
        )?;
        bindings::wasmcloud::credential_broker::types::add_to_linker::<_, SharedCtx>(
            linker,
            extract_active_ctx,
        )?;
        self.bind_labels(&caller, &component, linker, &interfaces, unbound)
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        self.policy.on_unbind(workload_id);
        Ok(())
    }
}

impl WasmcloudBroker {
    fn bind_labels(
        &self,
        caller: &Arc<BrokerCaller>,
        component: &wasmtime::component::Component,
        linker: &mut wasmtime::component::Linker<SharedCtx>,
        interfaces: &WitInterfaces<'_>,
        unbound: impl Fn(&str) -> wasmtime::Error,
    ) -> anyhow::Result<()> {
        use bindings::named_imports::wasmcloud::{
            credential_broker::http_client,
            crypto::{signer, verifier},
        };

        // A label may belong to another provider even when this plugin serves
        // a different import of the same component.
        for (label, import) in component.component_type().imports(component.engine()) {
            let declared = |package: &str, interface: &str| {
                interfaces.iter().any(|entry| {
                    entry.name.as_deref() == Some(label)
                        && crate::plugin::entry_matches(entry, "wasmcloud", package, &[interface])
                })
            };
            if import.is_implements("wasmcloud:credential-broker/http-client@0.1.0")
                && declared("credential-broker", "http-client")
            {
                let inner = self
                    .policy
                    .client(caller, label)
                    .ok_or_else(|| unbound(label))?;
                http_client::add_to_linker_instance::<_, SharedCtx>(
                    &mut linker.instance(label)?,
                    self.bound(caller, label, inner, keys::Limits::default()),
                    extract_active_ctx,
                )?;
            } else if import.is_implements("wasmcloud:crypto/signer@0.1.0")
                && declared("crypto", "signer")
            {
                let inner = self
                    .policy
                    .signer(caller, label)
                    .ok_or_else(|| unbound(label))?;
                let limits = inner.limits();
                signer::add_to_linker_instance::<_, SharedCtx>(
                    &mut linker.instance(label)?,
                    self.bound(caller, label, inner, limits),
                    extract_active_ctx,
                )?;
            } else if import.is_implements("wasmcloud:crypto/verifier@0.1.0")
                && declared("crypto", "verifier")
            {
                let inner = self
                    .policy
                    .verifier(caller, label)
                    .ok_or_else(|| unbound(label))?;
                let limits = inner.limits();
                verifier::add_to_linker_instance::<_, SharedCtx>(
                    &mut linker.instance(label)?,
                    self.bound(caller, label, inner, limits),
                    extract_active_ctx,
                )?;
            }
        }
        Ok(())
    }
}

impl bindings::wasmcloud::crypto::types::Host for ActiveCtx<'_> {}
impl bindings::wasmcloud::credential_broker::types::Host for ActiveCtx<'_> {}
impl bindings::named_imports::wasmcloud::credential_broker::http_client::Host for ActiveCtx<'_> {}
impl bindings::named_imports::wasmcloud::crypto::signer::Host for ActiveCtx<'_> {}
impl bindings::named_imports::wasmcloud::crypto::verifier::Host for ActiveCtx<'_> {}

impl bindings::named_imports::wasmcloud::crypto::signer::HostWithStore<SharedCtx> for SharedCtx {
    async fn sign(
        accessor: &Accessor<SharedCtx, Self>,
        bound: BoundSigner,
        message: wasmtime::component::StreamReader<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, ErrorCode>> {
        let audit_id = crate::ids::now_v7().to_string();
        let audit = Audit::new(BrokerOutcome::Failed("canceled"), |outcome| {
            bound.audit(&audit_id, BrokerOperation::Sign, outcome)
        });
        let result = keys::sign(accessor, &bound.inner, &bound.limits, message).await;
        audit.record(key_outcome(&result));
        result
    }

    async fn get_key_info(
        _accessor: &Accessor<SharedCtx, Self>,
        bound: BoundSigner,
    ) -> wasmtime::Result<bindings::wasmcloud::crypto::signer::KeyInfo> {
        let audit_id = crate::ids::now_v7().to_string();
        bound.audit(
            &audit_id,
            BrokerOperation::KeyInfo,
            BrokerOutcome::Completed,
        );
        Ok(bound.inner.info())
    }
}

impl bindings::named_imports::wasmcloud::crypto::verifier::HostWithStore<SharedCtx> for SharedCtx {
    async fn verify(
        accessor: &Accessor<SharedCtx, Self>,
        bound: BoundVerifier,
        message: wasmtime::component::StreamReader<u8>,
        tag: Vec<u8>,
    ) -> wasmtime::Result<Result<bool, ErrorCode>> {
        let audit_id = crate::ids::now_v7().to_string();
        let audit = Audit::new(BrokerOutcome::Failed("canceled"), |outcome| {
            bound.audit(&audit_id, BrokerOperation::Verify, outcome)
        });
        let result = keys::verify(accessor, &bound.inner, &bound.limits, message, &tag).await;
        audit.record(key_outcome(&result));
        result
    }
}

impl bindings::named_imports::wasmcloud::credential_broker::http_client::HostWithStore<SharedCtx>
    for SharedCtx
{
    async fn send(
        accessor: &Accessor<SharedCtx, Self>,
        bound: BoundClient,
        request: wasmtime::component::Resource<wasmtime_wasi_http::p3::Request>,
    ) -> wasmtime::Result<
        Result<
            wasmtime::component::Resource<wasmtime_wasi_http::p3::Response>,
            bindings::wasmcloud::credential_broker::http_client::ErrorCode,
        >,
    > {
        client::send(accessor, &bound, request).await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn a_managed_component_is_refused_only_imports_with_no_deny_all_form() {
        let world = |iface: &str| WitWorld {
            imports: HashSet::from([WitInterface::from(iface)]),
            ..Default::default()
        };
        assert!(refuse_bypasses(&world("wasmcloud:secrets/reveal@2.1.0")).is_err());
        assert!(refuse_bypasses(&world("wasi:tls/client@0.3.0-draft")).is_err());
        assert!(refuse_bypasses(&world("wasi:http/client@0.3.0")).is_ok());
        assert!(refuse_bypasses(&world("wasi:sockets/tcp@0.2.0")).is_ok());
        assert!(refuse_bypasses(&world("wasi:http/types@0.3.0")).is_ok());
        assert!(refuse_bypasses(&world("wasmcloud:secrets/store@2.1.0")).is_ok());
    }

    #[test]
    fn an_audit_dropped_before_its_outcome_records_a_cancel() {
        let seen = std::sync::Mutex::new(Vec::new());
        let audit = |on_cancel| {
            Audit::new(on_cancel, |outcome: BrokerOutcome<'_>| {
                seen.lock().unwrap().push(format!("{outcome:?}"));
            })
        };
        drop(audit(BrokerOutcome::Failed("canceled")));
        drop(audit(BrokerOutcome::Indeterminate("canceled")));
        audit(BrokerOutcome::Failed("canceled")).record(BrokerOutcome::Completed);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                r#"Failed("canceled")"#,
                r#"Indeterminate("canceled")"#,
                "Completed"
            ]
        );
    }

    #[test]
    fn managed_items_reject_socket_and_outgoing_http_overrides() {
        let check = |name: &str| {
            check_overrides(&WitWorld {
                imports: HashSet::from([WitInterface::from(name)]),
                ..Default::default()
            })
        };
        for name in [
            "wasi:sockets/types@0.3.0",
            "wasi:http/client@0.3.0",
            "wasi:http/outgoing-handler@0.2.0",
            "wasi:http@0.3.0",
        ] {
            assert!(check(name).is_err(), "{name}");
        }
        assert!(check("wasi:http/types@0.3.0").is_ok());
        assert!(check("wasi:filesystem/types@0.2.0").is_ok());
    }

    #[test]
    fn an_unlabeled_operation_import_is_refused_but_types_is_not() {
        let world = |name: Option<&str>, iface: &str| {
            let mut import = WitInterface::from(iface);
            import.name = name.map(str::to_string);
            WitWorld {
                imports: HashSet::from([import]),
                ..Default::default()
            }
        };
        for operation in [
            "wasmcloud:credential-broker/http-client@0.1.0",
            "wasmcloud:crypto/signer@0.1.0",
            "wasmcloud:crypto/verifier@0.1.0",
        ] {
            assert!(refuse_unlabeled(&world(None, operation)).is_err());
            assert!(refuse_unlabeled(&world(Some("grant"), operation)).is_ok());
        }
        for types in [
            "wasmcloud:credential-broker/types@0.1.0",
            "wasmcloud:crypto/types@0.1.0",
        ] {
            assert!(refuse_unlabeled(&world(None, types)).is_ok());
        }
    }
}
