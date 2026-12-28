//! Contains [`lift`] and [`lower`] functions to convert values from one component
//! instance to another in the context of a single [`wasmtime::Store`].

use tracing::trace;
use wasmtime::component::{ResourceAny, ResourceType, Val, types::Type};
use wasmtime::error::Context as _;
use wasmtime::{AsContextMut, StoreContextMut};
use wasmtime_wasi_io::streams::{DynInputStream, DynOutputStream};

use crate::engine::ctx::SharedCtx;

pub(crate) fn carries_resource(ty: &Type) -> bool {
    contains_resource(ty, true)
}

pub(crate) fn resource_in_payload(ty: &Type) -> bool {
    contains_resource(ty, false)
}

fn contains_resource(ty: &Type, direct: bool) -> bool {
    let nested = |ty: Type| contains_resource(&ty, direct);
    match ty {
        Type::Own(_) | Type::Borrow(_) => direct,
        Type::Stream(stream) => stream.ty().is_some_and(|ty| carries_resource(&ty)),
        Type::Future(future) => future.ty().is_some_and(|ty| carries_resource(&ty)),
        Type::List(list) => nested(list.ty()),
        Type::FixedLengthList(list) => nested(list.ty()),
        Type::Map(map) => nested(map.key()) || nested(map.value()),
        Type::Record(record) => record.fields().any(|f| nested(f.ty)),
        Type::Tuple(tuple) => tuple.types().any(nested),
        Type::Variant(variant) => variant.cases().any(|c| c.ty.is_some_and(nested)),
        Type::Option(option) => nested(option.ty()),
        Type::Result(result) => result.ok().is_some_and(nested) || result.err().is_some_and(nested),
        _ => false,
    }
}

pub(crate) fn carries_cross_store_handle(ty: &Type) -> bool {
    match ty {
        Type::Bool
        | Type::S8
        | Type::U8
        | Type::S16
        | Type::U16
        | Type::S32
        | Type::U32
        | Type::S64
        | Type::U64
        | Type::Float32
        | Type::Float64
        | Type::Char
        | Type::String
        | Type::Enum(_)
        | Type::Flags(_) => false,
        Type::List(list) => carries_cross_store_handle(&list.ty()),
        Type::FixedLengthList(list) => carries_cross_store_handle(&list.ty()),
        Type::Map(map) => {
            carries_cross_store_handle(&map.key()) || carries_cross_store_handle(&map.value())
        }
        Type::Record(record) => record
            .fields()
            .any(|field| carries_cross_store_handle(&field.ty)),
        Type::Tuple(tuple) => tuple.types().any(|ty| carries_cross_store_handle(&ty)),
        Type::Variant(variant) => variant
            .cases()
            .any(|case| case.ty.as_ref().is_some_and(carries_cross_store_handle)),
        Type::Option(option) => carries_cross_store_handle(&option.ty()),
        Type::Result(result) => {
            result.ok().as_ref().is_some_and(carries_cross_store_handle)
                || result
                    .err()
                    .as_ref()
                    .is_some_and(carries_cross_store_handle)
        }
        Type::Own(_) | Type::Borrow(_) | Type::Future(_) | Type::Stream(_) | Type::ErrorContext => {
            true
        }
    }
}

pub(crate) fn lower(store: &mut StoreContextMut<SharedCtx>, v: &Val) -> wasmtime::Result<Val> {
    match v {
        &Val::Bool(v) => Ok(Val::Bool(v)),
        &Val::S8(v) => Ok(Val::S8(v)),
        &Val::U8(v) => Ok(Val::U8(v)),
        &Val::S16(v) => Ok(Val::S16(v)),
        &Val::U16(v) => Ok(Val::U16(v)),
        &Val::S32(v) => Ok(Val::S32(v)),
        &Val::U32(v) => Ok(Val::U32(v)),
        &Val::S64(v) => Ok(Val::S64(v)),
        &Val::U64(v) => Ok(Val::U64(v)),
        &Val::Float32(v) => Ok(Val::Float32(v)),
        &Val::Float64(v) => Ok(Val::Float64(v)),
        &Val::Char(v) => Ok(Val::Char(v)),
        Val::String(v) => Ok(Val::String(v.clone())),
        Val::List(vs) => {
            let vs = vs
                .iter()
                .map(|v| lower(store, v))
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::List(vs))
        }
        Val::FixedLengthList(vs) => {
            let vs = vs
                .iter()
                .map(|v| lower(store, v))
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::FixedLengthList(vs))
        }
        Val::Map(vs) => {
            let vs = vs
                .iter()
                .map(|(k, v)| {
                    let k = lower(store, k)?;
                    let v = lower(store, v)?;
                    Ok((k, v))
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::Map(vs))
        }
        Val::Record(vs) => {
            let vs = vs
                .iter()
                .map(|(name, v)| {
                    let v = lower(store, v)?;
                    Ok((name.clone(), v))
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::Record(vs))
        }
        Val::Tuple(vs) => {
            let vs = vs
                .iter()
                .map(|v| lower(store, v))
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::Tuple(vs))
        }
        Val::Variant(k, v) => {
            if let Some(v) = v {
                let v = lower(store, v)?;
                Ok(Val::Variant(k.clone(), Some(Box::new(v))))
            } else {
                Ok(Val::Variant(k.clone(), None))
            }
        }
        Val::Enum(v) => Ok(Val::Enum(v.clone())),
        Val::Option(v) => {
            if let Some(v) = v {
                let v = lower(store, v)?;
                Ok(Val::Option(Some(Box::new(v))))
            } else {
                Ok(Val::Option(None))
            }
        }
        Val::Result(v) => match v {
            Ok(v) => {
                if let Some(v) = v {
                    let v = lower(store, v)?;
                    Ok(Val::Result(Ok(Some(Box::new(v)))))
                } else {
                    Ok(Val::Result(Ok(None)))
                }
            }
            Err(v) => {
                if let Some(v) = v {
                    let v = lower(store, v)?;
                    Ok(Val::Result(Err(Some(Box::new(v)))))
                } else {
                    Ok(Val::Result(Err(None)))
                }
            }
        },
        Val::Flags(v) => Ok(Val::Flags(v.clone())),
        &Val::Resource(any) => {
            if any.ty() == ResourceType::host::<DynInputStream>() {
                forward_native_stream::<DynInputStream>(store, any)
            } else if any.ty() == ResourceType::host::<DynOutputStream>() {
                forward_native_stream::<DynOutputStream>(store, any)
            } else {
                trace!(resource = ?any, "lowering resource");
                let res = any
                    .try_into_resource(store.as_context_mut())
                    .context("failed to lower resource")?;
                if res.owned() {
                    trace!("lowering owned resource");
                    Ok(Val::Resource(
                        store
                            .data_mut()
                            .table
                            .delete(res)
                            .context("owned resource not in table")?,
                    ))
                } else {
                    trace!("lowering borrowed resource");
                    Ok(Val::Resource(
                        store
                            .data_mut()
                            .table
                            .get(&res)
                            .context("borrowed resource not in table")
                            .cloned()?,
                    ))
                }
            }
        }
        Val::Future(v) => Ok(Val::Future(v.clone())),
        Val::Stream(v) => Ok(Val::Stream(v.clone())),
        Val::ErrorContext(v) => Ok(Val::ErrorContext(v.clone())),
    }
}

/// Both instances use the same WASI table. Keep the entry in place so its
/// parent and subscribed pollables remain attached. Converting a lifted borrow
/// releases its scoped host slot and gives the callee a synthetic borrow.
fn forward_native_stream<T: 'static>(
    store: &mut StoreContextMut<SharedCtx>,
    any: ResourceAny,
) -> wasmtime::Result<Val> {
    if any.owned() {
        Ok(Val::Resource(any))
    } else {
        let borrow = any.try_into_resource::<T>(store.as_context_mut())?;
        Ok(Val::Resource(borrow.try_into_resource_any(store)?))
    }
}

/// Dynamic-linker call params ready for the callee, plus the borrows that
/// crossed by identity and must be released once the callee returns.
pub(crate) struct LoweredParams {
    pub(crate) vals: Vec<Val>,
    identity_borrows: Vec<ResourceAny>,
}

impl LoweredParams {
    /// Release the borrow slots of the handles lowered by identity.
    ///
    /// Lifting a guest `borrow` creates a borrow slot in the host table, scoped
    /// to the import call. The copy path in [`lower`] clears it as a side
    /// effect of `try_into_resource`; the identity path hands the handle
    /// through untouched, so the slot would outlive the call and trap the
    /// caller with "borrow handles still remain at the end of the call".
    pub(crate) fn release_identity_borrows(
        &self,
        mut store: impl AsContextMut<Data = SharedCtx>,
    ) -> wasmtime::Result<()> {
        for any in &self.identity_borrows {
            trace!(resource = ?any, "releasing identity-lowered borrow after linked call");
            if any.ty() == ResourceType::host::<crate::engine::companion::CompanionResource>() {
                any.try_into_resource::<crate::engine::companion::CompanionResource>(
                    store.as_context_mut(),
                )
                .context("failed to release identity-lowered companion borrow")?;
            } else {
                any.try_into_resource::<ResourceAny>(store.as_context_mut())
                    .context("failed to release identity-lowered borrow")?;
            }
        }
        Ok(())
    }
}

/// Lower dynamic-linker call params, using each param's declared type so host
/// resource handles cross the linker by identity (see [`lower_with_type`]).
pub(crate) fn lower_params(
    store: &mut StoreContextMut<'_, SharedCtx>,
    params: &[Val],
    param_tys: &[Type],
) -> wasmtime::Result<LoweredParams> {
    if params.len() != param_tys.len() {
        return Err(wasmtime::format_err!(
            "dynamic call arity mismatch: {} args vs {} param types",
            params.len(),
            param_tys.len()
        ));
    }
    let mut lowered = LoweredParams {
        vals: Vec::with_capacity(params.len()),
        identity_borrows: Vec::new(),
    };
    for (v, ty) in params.iter().zip(param_tys) {
        let v = lower_with_type(store, v, ty, &mut lowered.identity_borrows)?;
        lowered.vals.push(v);
    }
    Ok(lowered)
}

/// Lift a dynamic-linker call's result values back into the caller's store,
/// writing each into `results` (see [`lift`]).
pub(crate) fn lift_results(
    store: &mut StoreContextMut<'_, SharedCtx>,
    results_buf: Vec<Val>,
    results: &mut [Val],
) -> wasmtime::Result<()> {
    for (i, v) in results_buf.into_iter().enumerate() {
        *results.get_mut(i).context("result index out of bounds")? = lift(store, v)?;
    }
    Ok(())
}

/// Lower `v` against its declared type `ty`, walking into compound values so a
/// linked component's handle crosses by identity wherever it is nested. Each
/// borrow passed through this way is pushed onto `identity_borrows`.
fn lower_with_type(
    store: &mut StoreContextMut<SharedCtx>,
    v: &Val,
    ty: &Type,
    identity_borrows: &mut Vec<ResourceAny>,
) -> wasmtime::Result<Val> {
    if !carries_cross_store_handle(ty) {
        return lower(store, v);
    }
    match (ty, v) {
        (Type::Own(resource_ty) | Type::Borrow(resource_ty), &Val::Resource(any))
            if (*resource_ty == ResourceType::host::<ResourceAny>()
                && any.ty() == ResourceType::host::<ResourceAny>())
                || (*resource_ty
                    == ResourceType::host::<crate::engine::companion::CompanionResource>()
                    && any.ty()
                        == ResourceType::host::<crate::engine::companion::CompanionResource>()) =>
        {
            trace!(resource = ?any, "lowering host resource by identity");
            if matches!(ty, Type::Borrow(_)) && !any.owned() {
                identity_borrows.push(any);
            }
            Ok(Val::Resource(any))
        }
        (Type::List(list), Val::List(vs)) => {
            let ty = list.ty();
            let vs = vs
                .iter()
                .map(|v| lower_with_type(store, v, &ty, identity_borrows));
            Ok(Val::List(vs.collect::<wasmtime::Result<_>>()?))
        }
        (Type::FixedLengthList(list), Val::FixedLengthList(vs)) => {
            let ty = list.ty();
            let vs = vs
                .iter()
                .map(|v| lower_with_type(store, v, &ty, identity_borrows));
            Ok(Val::FixedLengthList(vs.collect::<wasmtime::Result<_>>()?))
        }
        (Type::Map(map), Val::Map(vs)) => {
            let (key_ty, value_ty) = (map.key(), map.value());
            let vs = vs.iter().map(|(k, v)| {
                Ok((
                    lower_with_type(store, k, &key_ty, identity_borrows)?,
                    lower_with_type(store, v, &value_ty, identity_borrows)?,
                ))
            });
            Ok(Val::Map(vs.collect::<wasmtime::Result<_>>()?))
        }
        (Type::Record(record), Val::Record(fields)) => {
            ensure_same_len("record fields", record.fields().len(), fields.len())?;
            let vs = record.fields().zip(fields).map(|(field, (name, v))| {
                Ok((
                    name.clone(),
                    lower_with_type(store, v, &field.ty, identity_borrows)?,
                ))
            });
            Ok(Val::Record(vs.collect::<wasmtime::Result<_>>()?))
        }
        (Type::Tuple(tuple), Val::Tuple(vs)) => {
            ensure_same_len("tuple elements", tuple.types().len(), vs.len())?;
            let vs = tuple
                .types()
                .zip(vs)
                .map(|(ty, v)| lower_with_type(store, v, &ty, identity_borrows));
            Ok(Val::Tuple(vs.collect::<wasmtime::Result<_>>()?))
        }
        (Type::Variant(variant), Val::Variant(name, Some(payload))) => {
            let case_ty = variant
                .cases()
                .find(|case| case.name == name)
                .and_then(|case| case.ty)
                .with_context(|| format!("variant case '{name}' carries no payload type"))?;
            let payload = lower_with_type(store, payload, &case_ty, identity_borrows)?;
            Ok(Val::Variant(name.clone(), Some(Box::new(payload))))
        }
        (Type::Option(option), Val::Option(Some(payload))) => {
            let payload = lower_with_type(store, payload, &option.ty(), identity_borrows)?;
            Ok(Val::Option(Some(Box::new(payload))))
        }
        (Type::Result(result), Val::Result(Ok(Some(payload)))) => {
            let ok_ty = result.ok().context("result `ok` carries no payload type")?;
            let payload = lower_with_type(store, payload, &ok_ty, identity_borrows)?;
            Ok(Val::Result(Ok(Some(Box::new(payload)))))
        }
        (Type::Result(result), Val::Result(Err(Some(payload)))) => {
            let err_ty = result
                .err()
                .context("result `err` carries no payload type")?;
            let payload = lower_with_type(store, payload, &err_ty, identity_borrows)?;
            Ok(Val::Result(Err(Some(Box::new(payload)))))
        }
        _ => lower(store, v),
    }
}

/// Error when a compound value's arity differs from its declared type's, so a
/// mismatched linked signature fails instead of `zip` dropping the extras.
fn ensure_same_len(what: &str, declared: usize, actual: usize) -> wasmtime::Result<()> {
    if declared != actual {
        return Err(wasmtime::format_err!(
            "linked call {what} mismatch: callee declares {declared}, caller passed {actual}"
        ));
    }
    Ok(())
}

pub(crate) fn lift(store: &mut StoreContextMut<SharedCtx>, v: Val) -> wasmtime::Result<Val> {
    match v {
        Val::Bool(v) => Ok(Val::Bool(v)),
        Val::S8(v) => Ok(Val::S8(v)),
        Val::U8(v) => Ok(Val::U8(v)),
        Val::S16(v) => Ok(Val::S16(v)),
        Val::U16(v) => Ok(Val::U16(v)),
        Val::S32(v) => Ok(Val::S32(v)),
        Val::U32(v) => Ok(Val::U32(v)),
        Val::S64(v) => Ok(Val::S64(v)),
        Val::U64(v) => Ok(Val::U64(v)),
        Val::Float32(v) => Ok(Val::Float32(v)),
        Val::Float64(v) => Ok(Val::Float64(v)),
        Val::Char(v) => Ok(Val::Char(v)),
        Val::String(v) => Ok(Val::String(v)),
        Val::List(vs) => {
            let vs = vs
                .into_iter()
                .map(|v| lift(store, v))
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::List(vs))
        }
        Val::FixedLengthList(vs) => {
            let vs = vs
                .into_iter()
                .map(|v| lift(store, v))
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::FixedLengthList(vs))
        }
        Val::Map(vs) => {
            let vs = vs
                .into_iter()
                .map(|(k, v)| {
                    let k = lift(store, k)?;
                    let v = lift(store, v)?;
                    Ok((k, v))
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::Map(vs))
        }
        Val::Record(vs) => {
            let vs = vs
                .into_iter()
                .map(|(name, v)| {
                    let v = lift(store, v)?;
                    Ok((name, v))
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::Record(vs))
        }
        Val::Tuple(vs) => {
            let vs = vs
                .into_iter()
                .map(|v| lift(store, v))
                .collect::<wasmtime::Result<_>>()?;
            Ok(Val::Tuple(vs))
        }
        Val::Variant(k, v) => {
            if let Some(v) = v {
                let v = lift(store, *v)?;
                Ok(Val::Variant(k, Some(Box::new(v))))
            } else {
                Ok(Val::Variant(k, None))
            }
        }
        Val::Enum(v) => Ok(Val::Enum(v)),
        Val::Option(v) => {
            if let Some(v) = v {
                let v = lift(store, *v)?;
                Ok(Val::Option(Some(Box::new(v))))
            } else {
                Ok(Val::Option(None))
            }
        }
        Val::Result(v) => match v {
            Ok(v) => {
                if let Some(v) = v {
                    let v = lift(store, *v)?;
                    Ok(Val::Result(Ok(Some(Box::new(v)))))
                } else {
                    Ok(Val::Result(Ok(None)))
                }
            }
            Err(v) => {
                if let Some(v) = v {
                    let v = lift(store, *v)?;
                    Ok(Val::Result(Err(Some(Box::new(v)))))
                } else {
                    Ok(Val::Result(Err(None)))
                }
            }
        },
        Val::Flags(v) => Ok(Val::Flags(v)),
        Val::Resource(any) => {
            if any.ty() == ResourceType::host::<DynInputStream>()
                || any.ty() == ResourceType::host::<DynOutputStream>()
            {
                Ok(Val::Resource(any))
            } else {
                trace!(resource = ?any, "lifting resource");
                let res = store.data_mut().table.push(any)?;
                Ok(Val::Resource(
                    res.try_into_resource_any(store.as_context_mut())?,
                ))
            }
        }
        Val::Future(v) => Ok(Val::Future(v)),
        Val::Stream(v) => Ok(Val::Stream(v)),
        Val::ErrorContext(v) => Ok(Val::ErrorContext(v)),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::engine::ctx::Ctx;

    fn make_store() -> wasmtime::Store<SharedCtx> {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();

        let mut config = wasmtime::Config::new();
        config.wasm_component_model(true);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let ctx = Ctx::builder("test-workload", "test-component").build();
        wasmtime::Store::new(&engine, SharedCtx::new(ctx))
    }

    #[test]
    fn linked_wasi_streams_keep_their_parent_and_pollables() -> wasmtime::Result<()> {
        use wasmtime::component::Resource;
        use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
        use wasmtime_wasi_io::poll::{Pollable, subscribe};

        fn check<T: Pollable>(
            store: &mut wasmtime::Store<SharedCtx>,
            stream: T,
        ) -> wasmtime::Result<()> {
            let table = &mut store.data_mut().table;
            let parent = table.push(())?;
            let stream = table.push_child(stream, &parent)?;
            let rep = stream.rep();
            let child = subscribe(table, Resource::<T>::new_borrow(rep))?;

            let borrow = Resource::<T>::new_borrow(rep).try_into_resource_any(&mut *store)?;
            let Val::Resource(borrow) = lower(&mut store.as_context_mut(), &Val::Resource(borrow))?
            else {
                panic!("expected borrowed stream")
            };
            let borrow = borrow.try_into_resource::<T>(&mut *store)?;
            assert!(!borrow.owned());
            assert_eq!(borrow.rep(), rep);

            let owned = stream.try_into_resource_any(&mut *store)?;
            let lowered = lower(&mut store.as_context_mut(), &Val::Resource(owned))?;
            let Val::Resource(returned) = lift(&mut store.as_context_mut(), lowered)? else {
                panic!("expected owned stream")
            };
            assert_eq!(returned, owned);
            let stream = returned.try_into_resource::<T>(&mut *store)?;
            let table = &mut store.data_mut().table;
            assert_eq!(table.iter_children(&parent)?.count(), 1);
            assert_eq!(table.iter_children(&stream)?.count(), 1);
            table.delete(child)?;
            table.delete(stream)?;
            table.delete(parent)?;
            assert!(table.is_empty());
            Ok(())
        }

        let mut store = make_store();
        check::<DynInputStream>(&mut store, Box::new(MemoryInputPipe::new(&b"input"[..])))?;
        check::<DynOutputStream>(&mut store, Box::new(MemoryOutputPipe::new(32)))
    }

    #[test]
    fn guest_can_forward_borrowed_output_stream_and_write_again() -> wasmtime::Result<()> {
        use wasmtime::component::{Component, Linker, Resource};
        use wasmtime_wasi::p2::pipe::MemoryOutputPipe;

        let mut store = make_store();
        let component = Component::new(
            store.engine(),
            wat::parse_str(
                r#"(component
            (import "stream" (type $s (sub resource)))
            (import "forward" (func $f (param "stream" (borrow $s))))
            (core func $f (canon lower (func $f)))
            (core func $drop (canon resource.drop $s))
            (core module $m
                (import "" "f" (func $f (param i32)))
                (import "" "drop" (func $drop (param i32)))
                (func (export "twice") (param i32)
                    local.get 0 call $f local.get 0 call $f local.get 0 call $drop))
            (core instance $m (instantiate $m (with "" (instance
                (export "f" (func $f)) (export "drop" (func $drop))))))
            (func (export "twice") (param "stream" (borrow $s))
                (canon lift (core func $m "twice"))))"#,
            )?,
        )?;
        let mut linker = Linker::<SharedCtx>::new(store.engine());
        linker
            .root()
            .resource("stream", ResourceType::host::<DynOutputStream>(), |_, _| {
                Ok(())
            })?;
        linker.root().func_new("forward", |mut cx, ty, args, _| {
            let types = ty.params().map(|(_, t)| t).collect::<Vec<_>>();
            let params = lower_params(&mut cx, args, &types)?;
            let [Val::Resource(output)] = params.vals[..] else {
                panic!("expected a native output stream")
            };
            let output = output.try_into_resource::<DynOutputStream>(&mut cx)?;
            assert!(!output.owned());
            let writer = cx.data_mut().table.get_mut(&output)?;
            assert!(writer.check_write()? >= 1);
            writer.write(bytes::Bytes::from_static(b"x"))?;
            params.release_identity_borrows(&mut cx)
        })?;
        let instance = linker.instantiate(&mut store, &component)?;
        let pipe = MemoryOutputPipe::new(32);
        let resource = store
            .data_mut()
            .table
            .push(Box::new(pipe.clone()) as DynOutputStream)?;
        let twice =
            instance.get_typed_func::<(Resource<DynOutputStream>,), ()>(&mut store, "twice")?;
        twice.call(&mut store, (Resource::new_borrow(resource.rep()),))?;
        assert_eq!(&pipe.contents()[..], b"xx");
        store.data_mut().table.delete(resource)?;
        assert!(store.data().table.is_empty());
        Ok(())
    }

    #[test]
    fn map_lower_scalars() {
        let mut store = make_store();
        let mut cx = store.as_context_mut();
        let val = Val::Map(vec![
            (Val::String("foo".into()), Val::U32(1)),
            (Val::String("bar".into()), Val::U32(2)),
        ]);
        assert_eq!(lower(&mut cx, &val).unwrap(), val);
    }

    #[test]
    fn map_lift_scalars() {
        let mut store = make_store();
        let mut cx = store.as_context_mut();
        let val = Val::Map(vec![
            (Val::Bool(true), Val::String("yes".into())),
            (Val::Bool(false), Val::String("no".into())),
        ]);
        assert_eq!(lift(&mut cx, val.clone()).unwrap(), val);
    }

    #[test]
    fn map_empty() {
        let mut store = make_store();
        let mut cx = store.as_context_mut();
        let val = Val::Map(vec![]);
        assert_eq!(lower(&mut cx, &val).unwrap(), val);
        assert_eq!(lift(&mut cx, val.clone()).unwrap(), val);
    }

    #[test]
    fn map_preserves_order_and_duplicate_keys() {
        // Val::Map is a Vec — no deduplication, insertion order preserved
        let mut store = make_store();
        let mut cx = store.as_context_mut();
        let val = Val::Map(vec![
            (Val::U32(1), Val::String("first".into())),
            (Val::U32(1), Val::String("duplicate".into())),
        ]);
        assert_eq!(lower(&mut cx, &val).unwrap(), val);
    }

    #[test]
    fn map_nested_roundtrip() {
        let mut store = make_store();
        let mut cx = store.as_context_mut();
        let val = Val::Map(vec![(
            Val::String("nums".into()),
            Val::List(vec![Val::U32(1), Val::U32(2), Val::U32(3)]),
        )]);
        let lowered = lower(&mut cx, &val).unwrap();
        let lifted = lift(&mut cx, lowered).unwrap();
        assert_eq!(lifted, val);
    }

    #[test]
    fn linked_values_preserve_nested_payloads_and_scalar_boundaries() -> wasmtime::Result<()> {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
        let engine = wasmtime::Engine::default();
        let ctx = Ctx::builder("test-workload", "test-component").build();
        let mut store = wasmtime::Store::new(&engine, SharedCtx::new(ctx));
        let scalars = vec![
            Val::Bool(false),
            Val::S8(i8::MIN),
            Val::U8(u8::MAX),
            Val::S16(i16::MIN),
            Val::U16(u16::MAX),
            Val::S32(i32::MIN),
            Val::U32(u32::MAX),
            Val::S64(i64::MIN),
            Val::U64(u64::MAX),
            Val::Float32(-1.5),
            Val::Float64(2.5),
            Val::Char('🦀'),
            Val::String("héllo".into()),
            Val::Enum("ready".into()),
            Val::Flags(vec!["read".into(), "write".into()]),
        ];
        let nested = Val::Record(vec![
            ("scalars".into(), Val::Tuple(scalars.clone())),
            ("list".into(), Val::List(vec![Val::U8(1), Val::U8(2)])),
            ("fixed".into(), Val::FixedLengthList(vec![Val::U8(3)])),
            (
                "case".into(),
                Val::Variant("ready".into(), Some(Box::new(Val::U32(4)))),
            ),
            ("empty-case".into(), Val::Variant("empty".into(), None)),
            (
                "some".into(),
                Val::Option(Some(Box::new(Val::String("value".into())))),
            ),
            ("none".into(), Val::Option(None)),
            (
                "ok".into(),
                Val::Result(Ok(Some(Box::new(Val::Bool(true))))),
            ),
            ("unit-ok".into(), Val::Result(Ok(None))),
            (
                "err".into(),
                Val::Result(Err(Some(Box::new(Val::String("failed".into()))))),
            ),
            ("unit-err".into(), Val::Result(Err(None))),
        ]);
        let mut cx = store.as_context_mut();
        assert_eq!(lower(&mut cx, &nested)?, nested);
        assert_eq!(lift(&mut cx, nested.clone())?, nested);
        let mut results = vec![Val::Bool(true); scalars.len()];
        lift_results(&mut cx, scalars.clone(), &mut results)?;
        assert_eq!(results, scalars);
        assert!(lift_results(&mut cx, vec![Val::Bool(false)], &mut []).is_err());
        assert!(lower_params(&mut cx, &[Val::U32(1)], &[]).is_err());
        let params = lower_params(&mut cx, &[Val::U32(1)], &[Type::U32])?;
        assert_eq!(params.vals, vec![Val::U32(1)]);
        params.release_identity_borrows(&mut store)?;
        Ok(())
    }
}
