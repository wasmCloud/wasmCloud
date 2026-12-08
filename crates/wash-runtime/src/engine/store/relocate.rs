//! Relocating `Val` trees across the store boundary for cross-store linked
//! calls.
//!
//! [`extract`] lifts an argument or result into a [`Relocated`] tree.
//! [`inject`] reconstructs that value in the receiving store. Plain subtrees
//! are copied. Streams and futures use bounded channels, recursively relocating
//! values when each item becomes available. Resource proxies retain the
//! owning instance and route drops to its table.
//!
//! Error contexts cross as messages and are recreated in the receiving store.

use wasmtime::component::{
    FutureAny, FutureReader, Lift, Lower, ResourceAny, StreamAny, StreamReader, Type, Val,
};
use wasmtime::{AsContextMut as _, StoreContextMut};

use crate::engine::ctx::SharedCtx;
use crate::engine::store::resource_bridge::{self, ProxyResource};
use crate::engine::store::stream_pump::{self, Done};

/// A value prepared to cross the store boundary: a copyable `Val`, or a
/// `stream<T>` carried as its producer (the source was `pipe`d in the origin
/// store). Aggregates recurse so streams nested anywhere are handled.
pub enum Relocated {
    Val(Val),
    ErrorMessage(super::error_context::Message),
    Payload(super::dynamic_payload::Transfer),
    /// A `stream<T>`, carried as a closure that builds the destination stream
    /// (it captures the typed producer; inject just calls it).
    Stream(ValFactory),
    /// A `future<T>`, carried the same way as a stream — a closure that builds
    /// the destination future from the paired receiver.
    Future(ValFactory),
    /// An owned resource kept alive in its companion until delivery or cancellation.
    CompanionResource(ValFactory),
    /// A `resource` handle, carried as a `proxy_id` into the plugin store's
    /// [`resource_bridge::ResourceRegistry`]. `owned` records whether it crossed
    /// as `own` (ownership transferred) or `borrow` (lent for the call).
    Resource {
        proxy: ProxyResource,
        owned: bool,
    },
    List(Vec<Relocated>),
    FixedLengthList(Vec<Relocated>),
    Tuple(Vec<Relocated>),
    Record(Vec<(String, Relocated)>),
    Variant(String, Box<Relocated>),
    Option(Box<Relocated>),
    Result(Result<Box<Relocated>, Box<Relocated>>),
    Map(Vec<(Relocated, Relocated)>),
}

/// Builds a `stream<T>`/`future<T>` value in the destination store from a
/// pre-wired producer (it captures the source side's pump endpoint).
pub(crate) type ValFactory =
    Box<dyn FnOnce(StoreContextMut<SharedCtx>) -> wasmtime::Result<Val> + Send>;

/// Set up a no-buffering pump for a `stream<T>`: `pipe` the source reader (in
/// `src`) into a channel, and return a factory that builds the destination
/// stream from the channel's producer, plus the pump's drain signal.
pub(crate) fn bridge_stream<T>(
    src: StoreContextMut<SharedCtx>,
    any: StreamAny,
) -> wasmtime::Result<(ValFactory, Done)>
where
    T: Lift + Lower + Send + Sync + 'static,
{
    let (producer, done) = stream_pump::relay_stream::<T, _>(src, any)?;
    let factory: ValFactory = Box::new(move |mut dst: StoreContextMut<SharedCtx>| {
        let reader = StreamReader::new(dst.as_context_mut(), producer)?;
        let any = reader.try_into_stream_any(dst)?;
        Ok(Val::Stream(any))
    });
    Ok((factory, done))
}

/// Set up a one-shot pump for a `future<T>`: `pipe` the source future (in `src`)
/// into a [`stream_pump::FutureSink`], and return a factory that builds the
/// destination future from the paired receiver, plus the pump's completion
/// signal.
pub(crate) fn bridge_future<T>(
    mut src: StoreContextMut<SharedCtx>,
    any: FutureAny,
) -> wasmtime::Result<(ValFactory, Done)>
where
    T: Lift + Lower + Send + Sync + 'static,
{
    let reader = FutureReader::<T>::try_from_future_any(any)?;
    let (sink, rx, done) = stream_pump::future_channel::<T>();
    let completion = sink.completion();
    reader.pipe(src.as_context_mut(), sink)?;
    let factory: ValFactory = Box::new(move |mut dst: StoreContextMut<SharedCtx>| {
        let reader = FutureReader::new(dst.as_context_mut(), async move {
            let _completion = completion;
            rx.await
                .map_err(|_| wasmtime::format_err!("future bridge: source dropped before value"))
        })?;
        let any = reader.try_into_future_any(dst)?;
        Ok(Val::Future(any))
    });
    Ok((factory, done))
}

/// Dispatch frequently used payloads directly to their typed pumps.
macro_rules! bridgeable_elements {
    ($($variant:ident => $t:ty),* $(,)?) => {
        /// Dispatch a `stream<T>` to a typed pump by its element type.
        fn stream_factory(
            src: StoreContextMut<SharedCtx>,
            any: StreamAny,
            payload: &Type,
        ) -> wasmtime::Result<(Relocated, Done)> {
            let (factory, done) = match payload {
                $(Type::$variant => bridge_stream::<$t>(src, any),)*
                Type::ErrorContext => super::error_context::stream(src, any),
                other => match src.data().stream_payloads.stream(other) {
                    Some(factory) => factory(src, any),
                    None => return super::dynamic_payload::extract(src, Val::Stream(any), other),
                },
            }?;
            Ok((Relocated::Stream(factory), done))
        }

        /// Dispatch a `future<T>` to a typed pump by its element type.
        fn future_factory(
            src: StoreContextMut<SharedCtx>,
            any: FutureAny,
            payload: &Type,
        ) -> wasmtime::Result<(Relocated, Done)> {
            let (factory, done) = match payload {
                $(Type::$variant => bridge_future::<$t>(src, any),)*
                Type::ErrorContext => super::error_context::future(src, any),
                other => match src.data().stream_payloads.future(other) {
                    Some(factory) => factory(src, any),
                    None => return super::dynamic_payload::extract(src, Val::Future(any), other),
                },
            }?;
            Ok((Relocated::Future(factory), done))
        }
    };
}

bridgeable_elements!(
    Bool => bool, S8 => i8, U8 => u8, S16 => i16, U16 => u16,
    S32 => i32, U32 => u32, S64 => i64, U64 => u64,
    Float32 => f32, Float64 => f64, Char => char, String => String,
);

/// Whether `val` contains a store-bound handle (`stream`/`future`/`resource`)
/// anywhere, so we know whether structural relocation is
/// needed or the value can be copied wholesale.
fn contains_handle(val: &Val) -> bool {
    match val {
        Val::Stream(_) | Val::Future(_) | Val::Resource(_) | Val::ErrorContext(_) => true,
        Val::List(vs) | Val::FixedLengthList(vs) | Val::Tuple(vs) => vs.iter().any(contains_handle),
        Val::Record(fs) => fs.iter().any(|(_, v)| contains_handle(v)),
        Val::Variant(_, Some(v)) | Val::Option(Some(v)) => contains_handle(v),
        Val::Result(Ok(Some(v))) | Val::Result(Err(Some(v))) => contains_handle(v),
        Val::Map(es) => es
            .iter()
            .any(|(k, v)| contains_handle(k) || contains_handle(v)),
        _ => false,
    }
}

/// Relocate a `resource` handle across the boundary. On a **caller** store the
/// handle is one of our proxies, so its `proxy_id` is read out (removing the
/// proxy for an `own` transfer, leaving it for a `borrow`). On a **plugin** store
/// the handle is a real resource, so it is registered — kept alive and reachable
/// by later method calls and the eventual drop. A store with neither role rejects
/// it (resources cross only between a host component plugin and its callers).
fn extract_resource(
    mut store: StoreContextMut<SharedCtx>,
    any: ResourceAny,
    owned: bool,
) -> wasmtime::Result<Relocated> {
    if any.ty() == resource_bridge::proxy_resource_type() {
        let res = any.try_into_resource::<ProxyResource>(store.as_context_mut())?;
        let proxy = if owned {
            store.data_mut().table.delete(res)?
        } else {
            let proxy =
                store.data().table.get(&res).map_err(|e| {
                    wasmtime::format_err!("proxy resource not in caller table: {e}")
                })?;
            ProxyResource::borrowed(proxy.proxy_id)
        };
        Ok(Relocated::Resource { proxy, owned })
    } else if store.data().resource_registry.is_some() {
        // A plugin borrow is valid only until this import returns. A cancelled
        // workload call may still be using its arguments after that point.
        if !owned {
            wasmtime::bail!("relocating a plugin borrow requires a scoped callback loan");
        }
        let proxy = resource_bridge::ResourceRegistry::owned_proxy(store, any)?;
        Ok(Relocated::Resource { proxy, owned })
    } else {
        wasmtime::bail!(
            "cross-store bridge: a `resource` handle reached a store with no resource bridge \
             (resources cross only between a host component plugin and its callers)"
        )
    }
}

/// Rebuild a relocated `resource` handle in `store`. On a **plugin** store this
/// looks up the real resource for an incoming call argument (removing it for an
/// `own` transfer, borrowing it otherwise); on a **caller** store it mints a
/// fresh proxy referencing the plugin-side real.
fn inject_resource(
    mut store: StoreContextMut<SharedCtx>,
    mut proxy: ProxyResource,
    owned: bool,
) -> wasmtime::Result<Val> {
    let proxy_id = proxy.proxy_id;
    if store.data().resource_registry.is_some() {
        let real = {
            let registry =
                store.data_mut().resource_registry.as_mut().ok_or_else(|| {
                    wasmtime::format_err!("resource registry unexpectedly missing")
                })?;
            if owned {
                registry.take(proxy_id)
            } else {
                registry.get(proxy_id)
            }
        };
        let real = real.ok_or_else(|| {
            wasmtime::format_err!("cross-store bridge: unknown proxied resource {proxy_id}")
        })?;
        proxy.disarm();
        Ok(Val::Resource(real))
    } else {
        if !owned {
            wasmtime::bail!("installing a borrowed plugin proxy requires a scoped argument slot");
        }
        let res = store.data_mut().table.push(proxy)?;
        let rep = res.rep();
        match res.try_into_resource_any(store.as_context_mut()) {
            Ok(any) => Ok(Val::Resource(any)),
            Err(error) => {
                store
                    .data_mut()
                    .table
                    .delete(wasmtime::component::Resource::<ProxyResource>::new_own(rep))?;
                Err(error)
            }
        }
    }
}

/// Extract a value from `store` (its origin), setting up a live channel pump for
/// each `stream<T>` (`reader.pipe` → no buffering) and pushing the pump's drain
/// signal into `dones`. Handle-free values/subtrees are copied wholesale.
pub(crate) fn extract(
    store: StoreContextMut<SharedCtx>,
    val: &Val,
    ty: &Type,
    dones: &mut Vec<Done>,
) -> wasmtime::Result<Relocated> {
    extract_counted(store, val, ty, dones, &mut 0)
}

pub(crate) fn counts_extracted_handle(value: &Val) -> bool {
    matches!(value, Val::Stream(_) | Val::Future(_))
        || matches!(value, Val::Resource(resource) if resource.ty() != wasmtime::component::ResourceType::host::<crate::engine::companion::CompanionResource>())
}

pub(crate) fn extract_counted(
    mut store: StoreContextMut<SharedCtx>,
    val: &Val,
    ty: &Type,
    dones: &mut Vec<Done>,
    extracted: &mut usize,
) -> wasmtime::Result<Relocated> {
    if !contains_handle(val) {
        return Ok(Relocated::Val(val.clone()));
    }
    let result = match (val, ty) {
        (Val::ErrorContext(_), Type::ErrorContext) => {
            let error = wasmtime::component::ErrorContext::from_val(store.as_context_mut(), val)?;
            let (message, done) = super::error_context::capture(store, error)?;
            dones.push(done);
            Ok(Relocated::ErrorMessage(message))
        }
        (Val::Stream(any), Type::Stream(st)) => {
            let (factory, done) = match st.ty() {
                Some(payload) => stream_factory(store, any.clone(), &payload)?,
                None => {
                    let (f, d) = bridge_stream::<()>(store, any.clone())?;
                    (Relocated::Stream(f), d)
                }
            };
            dones.push(done);
            Ok(factory)
        }
        (Val::Future(any), Type::Future(ft)) => {
            let (factory, done) = match ft.ty() {
                Some(payload) => future_factory(store, any.clone(), &payload)?,
                None => {
                    let (f, d) = bridge_future::<()>(store, any.clone())?;
                    (Relocated::Future(f), d)
                }
            };
            dones.push(done);
            Ok(factory)
        }
        (Val::Resource(any), Type::Own(_))
            if any.ty() == resource_bridge::proxy_resource_type() =>
        {
            extract_resource(store, *any, true)
        }
        (Val::Resource(any), Type::Own(_))
            if store.data().payload_owner.is_some()
                || any.ty()
                    == wasmtime::component::ResourceType::host::<
                        crate::engine::companion::CompanionResource,
                    >() =>
        {
            Ok(Relocated::CompanionResource(
                crate::engine::companion::take_payload_resource(store, *any, ty)?,
            ))
        }
        (Val::Resource(any), Type::Own(_)) => extract_resource(store, *any, true),
        (Val::Resource(any), Type::Borrow(_)) => extract_resource(store, *any, false),

        (Val::List(vs), Type::List(lt)) => {
            let et = lt.ty();
            let mut out = Vec::with_capacity(vs.len());
            for v in vs {
                out.push(extract_counted(
                    store.as_context_mut(),
                    v,
                    &et,
                    dones,
                    extracted,
                )?);
            }
            Ok(Relocated::List(out))
        }
        (Val::FixedLengthList(vs), Type::FixedLengthList(lt)) => {
            let et = lt.ty();
            let mut out = Vec::with_capacity(vs.len());
            for v in vs {
                out.push(extract_counted(
                    store.as_context_mut(),
                    v,
                    &et,
                    dones,
                    extracted,
                )?);
            }
            Ok(Relocated::FixedLengthList(out))
        }
        (Val::Tuple(vs), Type::Tuple(tt)) => {
            let tys: Vec<Type> = tt.types().collect();
            let mut out = Vec::with_capacity(vs.len());
            for (v, t) in vs.iter().zip(tys.iter()) {
                out.push(extract_counted(
                    store.as_context_mut(),
                    v,
                    t,
                    dones,
                    extracted,
                )?);
            }
            Ok(Relocated::Tuple(out))
        }
        (Val::Record(vs), Type::Record(rt)) => {
            let ftys: Vec<Type> = rt.fields().map(|f| f.ty).collect();
            let mut out = Vec::with_capacity(vs.len());
            for ((n, v), t) in vs.iter().zip(ftys.iter()) {
                out.push((
                    n.clone(),
                    extract_counted(store.as_context_mut(), v, t, dones, extracted)?,
                ));
            }
            Ok(Relocated::Record(out))
        }
        (Val::Option(Some(v)), Type::Option(ot)) => Ok(Relocated::Option(Box::new(
            extract_counted(store.as_context_mut(), v, &ot.ty(), dones, extracted)?,
        ))),
        (Val::Result(Ok(Some(v))), Type::Result(rt)) => {
            let it = rt
                .ok()
                .ok_or_else(|| wasmtime::format_err!("result `ok` is missing its type"))?;
            Ok(Relocated::Result(Ok(Box::new(extract_counted(
                store.as_context_mut(),
                v,
                &it,
                dones,
                extracted,
            )?))))
        }
        (Val::Result(Err(Some(v))), Type::Result(rt)) => {
            let it = rt
                .err()
                .ok_or_else(|| wasmtime::format_err!("result `err` is missing its type"))?;
            Ok(Relocated::Result(Err(Box::new(extract_counted(
                store.as_context_mut(),
                v,
                &it,
                dones,
                extracted,
            )?))))
        }
        (Val::Variant(case, Some(v)), Type::Variant(vt)) => {
            let case_ty = vt
                .cases()
                .find(|c| c.name == case)
                .and_then(|c| c.ty)
                .ok_or_else(|| {
                    wasmtime::format_err!("variant case `{case}` has no payload type")
                })?;
            Ok(Relocated::Variant(
                case.clone(),
                Box::new(extract_counted(
                    store.as_context_mut(),
                    v,
                    &case_ty,
                    dones,
                    extracted,
                )?),
            ))
        }
        (Val::Map(es), Type::Map(mt)) => {
            let kt = mt.key();
            let vt = mt.value();
            let mut out = Vec::with_capacity(es.len());
            for (k, v) in es {
                let k = extract_counted(store.as_context_mut(), k, &kt, dones, extracted)?;
                let v = extract_counted(store.as_context_mut(), v, &vt, dones, extracted)?;
                out.push((k, v));
            }
            Ok(Relocated::Map(out))
        }
        // A handle in a value/type mismatch (shouldn't happen for valid calls).
        _ => wasmtime::bail!("cross-store bridge: handle in an unexpected value/type position"),
    };
    if result.is_ok() && counts_extracted_handle(val) {
        *extracted += 1;
    }
    result
}

/// Materialize store-local handles that require a canonical guest call before
/// the synchronous argument transaction takes ownership of any resources.
pub(crate) async fn prepare(
    accessor: &wasmtime::component::Accessor<SharedCtx>,
    values: &mut [Relocated],
) -> wasmtime::Result<()> {
    for value in values {
        prepare_one(accessor, value).await?;
    }
    Ok(())
}

/// Retain the declared source type for reading, and prepare the writer with
/// the actual receiving instance's type. Distinct guest resources can have
/// identical layouts and must never be selected by layout alone.
pub(crate) async fn prepare_typed(
    accessor: &wasmtime::component::Accessor<SharedCtx>,
    value: &mut Relocated,
    ty: &Type,
) -> wasmtime::Result<()> {
    if crate::engine::value::resource_in_payload(ty) {
        bind_destination(value, ty);
    }
    prepare_one(accessor, value).await
}

fn bind_destination(value: &mut Relocated, ty: &Type) {
    match (value, ty) {
        (Relocated::Payload(p), Type::Stream(s)) => {
            if let Some(ty) = s.ty() {
                p.bind_destination(ty);
            }
        }
        (Relocated::Payload(p), Type::Future(f)) => {
            if let Some(ty) = f.ty() {
                p.bind_destination(ty);
            }
        }
        (Relocated::List(items), Type::List(t)) => {
            let elem = t.ty();
            items.iter_mut().for_each(|v| bind_destination(v, &elem));
        }
        (Relocated::FixedLengthList(items), Type::FixedLengthList(t)) => {
            let elem = t.ty();
            items.iter_mut().for_each(|v| bind_destination(v, &elem));
        }
        (Relocated::Tuple(items), Type::Tuple(t)) => {
            for (v, ty) in items.iter_mut().zip(t.types()) {
                bind_destination(v, &ty);
            }
        }
        (Relocated::Record(fields), Type::Record(t)) => {
            for ((_, v), field) in fields.iter_mut().zip(t.fields()) {
                bind_destination(v, &field.ty);
            }
        }
        (Relocated::Option(v), Type::Option(t)) => bind_destination(v, &t.ty()),
        (Relocated::Variant(name, v), Type::Variant(t)) => {
            if let Some(ty) = t.cases().find(|c| c.name == name).and_then(|c| c.ty) {
                bind_destination(v, &ty);
            }
        }
        (Relocated::Result(Ok(v)), Type::Result(t)) => {
            if let Some(ty) = t.ok() {
                bind_destination(v, &ty);
            }
        }
        (Relocated::Result(Err(v)), Type::Result(t)) => {
            if let Some(ty) = t.err() {
                bind_destination(v, &ty);
            }
        }
        (Relocated::Map(items), Type::Map(t)) => {
            let (kt, vt) = (t.key(), t.value());
            for (k, v) in items {
                bind_destination(k, &kt);
                bind_destination(v, &vt);
            }
        }
        _ => {}
    }
}

async fn prepare_one(
    accessor: &wasmtime::component::Accessor<SharedCtx>,
    value: &mut Relocated,
) -> wasmtime::Result<()> {
    match value {
        Relocated::Payload(_) => {
            let Relocated::Payload(transfer) =
                std::mem::replace(value, Relocated::Val(Val::Bool(false)))
            else {
                unreachable!()
            };
            *value = transfer.materialize(accessor).await?;
        }
        Relocated::ErrorMessage(message) => {
            *value = Relocated::Val(
                super::error_context::restore(accessor, message)
                    .await?
                    .into_val(),
            );
        }
        Relocated::List(items) | Relocated::FixedLengthList(items) | Relocated::Tuple(items) => {
            Box::pin(prepare(accessor, items)).await?;
        }
        Relocated::Record(fields) => {
            for (_, field) in fields {
                Box::pin(prepare_one(accessor, field)).await?;
            }
        }
        Relocated::Variant(_, item)
        | Relocated::Option(item)
        | Relocated::Result(Ok(item) | Err(item)) => Box::pin(prepare_one(accessor, item)).await?,
        Relocated::Map(entries) => {
            for (key, val) in entries {
                Box::pin(prepare_one(accessor, key)).await?;
                Box::pin(prepare_one(accessor, val)).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Inject a relocated value into `store` (its destination), creating a fresh
/// `stream<T>` from each producer.
pub(crate) fn inject(store: StoreContextMut<SharedCtx>, r: Relocated) -> wasmtime::Result<Val> {
    inject_argument(store, r, &mut Vec::new())
}

pub(crate) fn inject_argument(
    mut store: StoreContextMut<SharedCtx>,
    r: Relocated,
    loans: &mut Vec<std::sync::Arc<tokio::sync::oneshot::Sender<()>>>,
) -> wasmtime::Result<Val> {
    match r {
        Relocated::Val(v) => Ok(v),
        Relocated::ErrorMessage(_) | Relocated::Payload(_) => {
            wasmtime::bail!("error-context requires concurrent value transfer")
        }
        Relocated::CompanionResource(factory) => factory(store),
        Relocated::Stream(factory) | Relocated::Future(factory) => factory(store),
        Relocated::Resource { proxy, owned } => {
            if let Some(loan) = store
                .data()
                .resource_registry
                .as_ref()
                .and_then(|r| r.active_loan(proxy.proxy_id))
            {
                loans.push(loan);
            }
            inject_resource(store, proxy, owned)
        }
        Relocated::List(rs) => {
            let mut out = Vec::with_capacity(rs.len());
            for r in rs {
                out.push(inject_argument(store.as_context_mut(), r, loans)?);
            }
            Ok(Val::List(out))
        }
        Relocated::FixedLengthList(rs) => {
            let mut out = Vec::with_capacity(rs.len());
            for r in rs {
                out.push(inject_argument(store.as_context_mut(), r, loans)?);
            }
            Ok(Val::FixedLengthList(out))
        }
        Relocated::Tuple(rs) => {
            let mut out = Vec::with_capacity(rs.len());
            for r in rs {
                out.push(inject_argument(store.as_context_mut(), r, loans)?);
            }
            Ok(Val::Tuple(out))
        }
        Relocated::Record(fs) => {
            let mut out = Vec::with_capacity(fs.len());
            for (n, r) in fs {
                out.push((n, inject_argument(store.as_context_mut(), r, loans)?));
            }
            Ok(Val::Record(out))
        }
        Relocated::Variant(case, r) => Ok(Val::Variant(
            case,
            Some(Box::new(inject_argument(
                store.as_context_mut(),
                *r,
                loans,
            )?)),
        )),
        Relocated::Option(r) => Ok(Val::Option(Some(Box::new(inject_argument(
            store.as_context_mut(),
            *r,
            loans,
        )?)))),
        Relocated::Result(Ok(r)) => Ok(Val::Result(Ok(Some(Box::new(inject_argument(
            store.as_context_mut(),
            *r,
            loans,
        )?))))),
        Relocated::Result(Err(r)) => Ok(Val::Result(Err(Some(Box::new(inject_argument(
            store.as_context_mut(),
            *r,
            loans,
        )?))))),
        Relocated::Map(es) => {
            let mut out = Vec::with_capacity(es.len());
            for (k, v) in es {
                let k = inject_argument(store.as_context_mut(), k, loans)?;
                let v = inject_argument(store.as_context_mut(), v, loans)?;
                out.push((k, v));
            }
            Ok(Val::Map(out))
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::{Relocated, contains_handle, extract, inject, stream_pump};
    use crate::engine::ctx::{Ctx, SharedCtx};
    use wasmtime::AsContextMut as _;
    use wasmtime::component::{Component, StreamReader, Val, types::ComponentItem};

    fn make_store() -> wasmtime::Store<SharedCtx> {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();

        let mut config = wasmtime::Config::new();
        config.wasm_component_model(true);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let ctx = Ctx::builder("test-workload", "test-component").build();
        wasmtime::Store::new(&engine, SharedCtx::new(ctx))
    }

    // `contains_handle` decides the relocation fast path (copy wholesale) vs.
    // structural descent. Its `true` arms (`stream`/`future`/`resource`/
    // `error-context`) require a live store to construct and are covered by the
    // integration tests; here we pin the negative path and the recursion so a
    // handle-free value is never needlessly decomposed and a nested handle is
    // never missed structurally.

    #[test]
    fn primitives_have_no_handle() {
        for v in [
            Val::Bool(true),
            Val::S8(-1),
            Val::U8(1),
            Val::U32(7),
            Val::U64(9),
            Val::Float64(1.5),
            Val::Char('z'),
            Val::String("hi".into()),
            Val::Enum("a".into()),
            Val::Flags(vec!["x".into()]),
        ] {
            assert!(!contains_handle(&v), "{v:?} should have no handle");
        }
    }

    #[test]
    fn primitive_aggregates_have_no_handle() {
        let rec = Val::Record(vec![
            ("a".into(), Val::U32(1)),
            ("b".into(), Val::String("x".into())),
        ]);
        assert!(!contains_handle(&rec));
        assert!(!contains_handle(&Val::List(vec![Val::U8(1), Val::U8(2)])));
        assert!(!contains_handle(&Val::FixedLengthList(vec![
            Val::U8(1),
            Val::U8(2)
        ])));
        assert!(!contains_handle(&Val::Tuple(vec![
            Val::Bool(true),
            rec.clone()
        ])));
        assert!(!contains_handle(&Val::Option(Some(Box::new(Val::U32(1))))));
        assert!(!contains_handle(&Val::Option(None)));
        assert!(!contains_handle(&Val::Result(Ok(Some(Box::new(
            rec.clone()
        ))))));
        assert!(!contains_handle(&Val::Result(Err(None))));
        assert!(!contains_handle(&Val::Variant(
            "c".into(),
            Some(Box::new(Val::U32(1)))
        )));
        assert!(!contains_handle(&Val::Variant("c".into(), None)));
        assert!(!contains_handle(&Val::Map(vec![(
            Val::String("k".into()),
            Val::U32(1)
        )])));
    }

    #[test]
    fn deeply_nested_primitives_have_no_handle() {
        let deep = Val::List(vec![Val::Record(vec![(
            "x".into(),
            Val::Option(Some(Box::new(Val::Tuple(vec![
                Val::U32(1),
                Val::Map(vec![(Val::String("k".into()), Val::List(vec![Val::U8(0)]))]),
            ])))),
        )])]);
        assert!(!contains_handle(&deep));
    }

    #[test]
    fn inject_preserves_fixed_length_list() {
        let mut store = make_store();
        let relocated = Relocated::FixedLengthList(vec![
            Relocated::Val(Val::U8(1)),
            Relocated::Val(Val::U8(2)),
        ]);

        assert_eq!(
            inject(store.as_context_mut(), relocated).unwrap(),
            Val::FixedLengthList(vec![Val::U8(1), Val::U8(2)])
        );
    }

    #[test]
    fn extract_preserves_fixed_length_list() {
        let mut config = wasmtime::Config::new();
        config
            .wasm_component_model(true)
            .wasm_component_model_async(true)
            .wasm_component_model_fixed_length_lists(true);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let wasm = wat::parse_str(
            r#"
                (component
                    (type $stream (stream u8))
                    (type $fixed (list $stream 1))
                    (type $func (func (param "value" $fixed)))
                    (import "f" (func (type $func)))
                )
            "#,
        )
        .unwrap();
        let component = Component::new(&engine, wasm).unwrap();
        let ComponentItem::ComponentFunc(func_ty) = component
            .component_type()
            .imports(&engine)
            .next()
            .unwrap()
            .1
            .ty
        else {
            panic!("expected function import");
        };
        let ty = func_ty.params().next().unwrap().1;

        let ctx = Ctx::builder("test-workload", "test-component").build();
        let mut store = wasmtime::Store::new(&engine, SharedCtx::new(ctx));
        let (_consumer, producer, _done) = stream_pump::channel::<u8>(1);
        let reader = StreamReader::new(store.as_context_mut(), producer).unwrap();
        let stream = reader.try_into_stream_any(store.as_context_mut()).unwrap();
        let value = Val::FixedLengthList(vec![Val::Stream(stream)]);

        let relocated = extract(store.as_context_mut(), &value, &ty, &mut Vec::new()).unwrap();
        assert!(matches!(
            relocated,
            Relocated::FixedLengthList(values)
                if matches!(values.as_slice(), [Relocated::Stream(_)])
        ));
    }
}
