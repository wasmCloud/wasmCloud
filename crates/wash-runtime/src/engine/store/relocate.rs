//! Relocating `Val` trees across the store boundary for cross-store linked
//! calls.
//!
//! [`extract`] lifts an argument or result into a [`Relocated`] tree.
//! [`inject`] reconstructs that value in the receiving store. Plain subtrees
//! are copied. Streams and futures use bounded channels, recursively relocating
//! values when each item becomes available. Resource proxies retain the
//! owning instance and route drops to its table.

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
    /// A `stream<T>`, carried as a closure that builds the destination stream
    /// (it captures the typed producer; inject just calls it).
    Stream(ValFactory),
    /// A `future<T>`, carried the same way as a stream — a closure that builds
    /// the destination future from the paired receiver.
    Future(ValFactory),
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
        pub(crate) fn bridgeable_element_type(ty: &Type) -> bool {
            matches!(ty, $(Type::$variant)|*)
        }

        /// Dispatch a `stream<T>` to a typed pump by its element type.
        fn stream_factory(
            src: StoreContextMut<SharedCtx>,
            any: StreamAny,
            payload: &Type,
        ) -> wasmtime::Result<(Relocated, Done)> {
            let (factory, done) = match payload {
                $(Type::$variant => bridge_stream::<$t>(src, any),)*
                other => match src.data().stream_payloads.stream(other) {
                    Some(factory) => factory(src, any),
                    None => wasmtime::bail!(
                        "cross-store stream<{other:?}> payload is not registered in StreamPayloadRegistry"
                    ),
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
                other => match src.data().stream_payloads.future(other) {
                    Some(factory) => factory(src, any),
                    None => wasmtime::bail!(
                        "cross-store future<{other:?}> payload is not registered in StreamPayloadRegistry"
                    ),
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
        // Valid only until the plugin's call returns, which the call it would
        // be lent to can outlive.
        if !owned {
            wasmtime::bail!("a plugin cannot lend its own resource to another store");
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

/// Visit every handle in `value`, in the order [`extract_counted`] counts them.
pub(crate) fn visit_handles(value: &Val, visit: &mut dyn FnMut(&Val)) {
    match value {
        Val::Resource(_) | Val::Stream(_) | Val::Future(_) => visit(value),
        Val::Tuple(items) | Val::List(items) | Val::FixedLengthList(items) => {
            for item in items {
                visit_handles(item, visit);
            }
        }
        Val::Record(fields) => {
            for (_, item) in fields {
                visit_handles(item, visit);
            }
        }
        Val::Map(entries) => {
            for (key, item) in entries {
                visit_handles(key, visit);
                visit_handles(item, visit);
            }
        }
        Val::Option(Some(item))
        | Val::Variant(_, Some(item))
        | Val::Result(Ok(Some(item)) | Err(Some(item))) => visit_handles(item, visit),
        _ => {}
    }
}

/// Close the streams and futures of a call that failed, past the first `moved`,
/// which [`extract_counted`] took out of this store. Every one is closed even if
/// another cannot be, and the first failure is returned.
#[cfg(feature = "host-component-plugins")]
pub(crate) fn close_unmoved(
    mut store: StoreContextMut<SharedCtx>,
    vals: &[Val],
    mut moved: usize,
) -> wasmtime::Result<()> {
    let mut first_error = None;
    for val in vals {
        visit_handles(val, &mut |handle| {
            if !is_stream_or_future(handle) {
                return;
            }
            if moved > 0 {
                moved -= 1;
                return;
            }
            let closed = match handle {
                Val::Stream(stream) => stream.clone().close(store.as_context_mut()),
                Val::Future(future) => future.clone().close(store.as_context_mut()),
                _ => Ok(()),
            };
            if let Err(error) = closed {
                first_error.get_or_insert(error);
            }
        });
    }
    first_error.map_or(Ok(()), Err)
}

fn is_stream_or_future(value: &Val) -> bool {
    matches!(value, Val::Stream(_) | Val::Future(_))
}

/// [`extract`], adding to `extracted` each stream and future it moves.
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
            wasmtime::bail!("cross-store error-context relocation is not supported")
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
    if result.is_ok() && is_stream_or_future(val) {
        *extracted += 1;
    }
    result
}

/// Inject a relocated value into `store` (its destination), creating a fresh
/// `stream<T>` from each producer.
pub(crate) fn inject(mut store: StoreContextMut<SharedCtx>, r: Relocated) -> wasmtime::Result<Val> {
    match r {
        Relocated::Val(v) => Ok(v),
        Relocated::Stream(factory) | Relocated::Future(factory) => factory(store),
        Relocated::Resource { proxy, owned } => inject_resource(store, proxy, owned),
        Relocated::List(rs) => {
            let mut out = Vec::with_capacity(rs.len());
            for r in rs {
                out.push(inject(store.as_context_mut(), r)?);
            }
            Ok(Val::List(out))
        }
        Relocated::FixedLengthList(rs) => {
            let mut out = Vec::with_capacity(rs.len());
            for r in rs {
                out.push(inject(store.as_context_mut(), r)?);
            }
            Ok(Val::FixedLengthList(out))
        }
        Relocated::Tuple(rs) => {
            let mut out = Vec::with_capacity(rs.len());
            for r in rs {
                out.push(inject(store.as_context_mut(), r)?);
            }
            Ok(Val::Tuple(out))
        }
        Relocated::Record(fs) => {
            let mut out = Vec::with_capacity(fs.len());
            for (n, r) in fs {
                out.push((n, inject(store.as_context_mut(), r)?));
            }
            Ok(Val::Record(out))
        }
        Relocated::Variant(case, r) => Ok(Val::Variant(
            case,
            Some(Box::new(inject(store.as_context_mut(), *r)?)),
        )),
        Relocated::Option(r) => Ok(Val::Option(Some(Box::new(inject(
            store.as_context_mut(),
            *r,
        )?)))),
        Relocated::Result(Ok(r)) => Ok(Val::Result(Ok(Some(Box::new(inject(
            store.as_context_mut(),
            *r,
        )?))))),
        Relocated::Result(Err(r)) => Ok(Val::Result(Err(Some(Box::new(inject(
            store.as_context_mut(),
            *r,
        )?))))),
        Relocated::Map(es) => {
            let mut out = Vec::with_capacity(es.len());
            for (k, v) in es {
                let k = inject(store.as_context_mut(), k)?;
                let v = inject(store.as_context_mut(), v)?;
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
        config
            .wasm_component_model(true)
            .wasm_component_model_async(true);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let ctx = Ctx::builder("test-workload", "test-component").build();
        wasmtime::Store::new(&engine, SharedCtx::new(ctx))
    }

    fn stream(store: &mut wasmtime::Store<SharedCtx>) -> Val {
        let (_consumer, producer, _done) = stream_pump::channel::<u8>(1);
        let reader = StreamReader::new(store.as_context_mut(), producer).unwrap();
        Val::Stream(reader.try_into_stream_any(store.as_context_mut()).unwrap())
    }

    // `contains_handle` decides the relocation fast path (copy wholesale) vs.
    // structural descent. A stream stands in for every handle here; the
    // `future`/`resource`/`error-context` arms are covered by the integration
    // tests.

    #[test]
    fn values_without_a_payload_have_no_handle() {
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
            Val::Option(None),
            Val::Result(Ok(None)),
            Val::Result(Err(None)),
            Val::Variant("c".into(), None),
        ] {
            assert!(!contains_handle(&v), "{v:?} should have no handle");
        }
    }

    /// An aggregate has a handle exactly when something inside it does. The
    /// handle sits last, so a scan that stops at the first element misses it.
    #[test]
    fn an_aggregate_has_a_handle_when_its_contents_do() {
        type Wrap = fn(Val) -> Val;
        let aggregates: [(&str, Wrap); 10] = [
            ("list", |v| Val::List(vec![Val::U8(1), v])),
            ("fixed-length list", |v| {
                Val::FixedLengthList(vec![Val::U8(1), v])
            }),
            ("tuple", |v| Val::Tuple(vec![Val::Bool(true), v])),
            ("record", |v| {
                Val::Record(vec![("a".into(), Val::U32(1)), ("b".into(), v)])
            }),
            ("variant", |v| Val::Variant("c".into(), Some(Box::new(v)))),
            ("option", |v| Val::Option(Some(Box::new(v)))),
            ("ok", |v| Val::Result(Ok(Some(Box::new(v))))),
            ("err", |v| Val::Result(Err(Some(Box::new(v))))),
            ("map key", |v| {
                Val::Map(vec![(Val::U8(1), Val::U8(1)), (v, Val::U8(1))])
            }),
            ("map value", |v| {
                Val::Map(vec![(Val::U8(1), Val::U8(1)), (Val::U8(1), v)])
            }),
        ];
        let mut store = make_store();
        assert!(contains_handle(&stream(&mut store)));
        for (name, wrap) in aggregates {
            assert!(!contains_handle(&wrap(Val::U8(2))), "{name} of scalars");
            assert!(
                contains_handle(&wrap(stream(&mut store))),
                "{name} holding a stream"
            );
        }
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
        let value = Val::FixedLengthList(vec![stream(&mut store)]);

        let relocated = extract(store.as_context_mut(), &value, &ty, &mut Vec::new()).unwrap();
        assert!(matches!(
            relocated,
            Relocated::FixedLengthList(values)
                if matches!(values.as_slice(), [Relocated::Stream(_)])
        ));
    }
}
