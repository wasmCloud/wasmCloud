//! Resource-aware value transfer between a caller and its companion stores.

use super::*;

pub(super) fn extract_params(
    store: &mut StoreContextMut<'_, SharedCtx>,
    params: &[Val],
    param_tys: &[Type],
) -> wasmtime::Result<Vec<CompanionVal>> {
    if params.len() != param_tys.len() {
        return Err(wasmtime::format_err!(
            "companion call arity mismatch: {} args vs {} param types",
            params.len(),
            param_tys.len()
        ));
    }
    let mut out = Vec::with_capacity(params.len());
    for (val, ty) in params.iter().zip(param_tys) {
        out.push(extract_val(store, val, ty)?);
    }
    Ok(out)
}

fn extract_val(
    store: &mut StoreContextMut<'_, SharedCtx>,
    val: &Val,
    ty: &Type,
) -> wasmtime::Result<CompanionVal> {
    if !carries_cross_store_handle(ty) {
        return Ok(CompanionVal::Plain(val.clone()));
    }
    if matches!(ty, Type::Stream(_) | Type::Future(_)) {
        // Both stores remain driven by their owning event loops, so the pump
        // does not need an additional task to retain either store until drain.
        let relocated = crate::engine::store::relocate::extract(
            store.as_context_mut(),
            val,
            ty,
            &mut Vec::new(),
        )?;
        return Ok(CompanionVal::Relocated(relocated));
    }
    match (ty, val) {
        (Type::Own(_), &Val::Resource(any)) => {
            if any.ty() != ResourceType::host::<CompanionResource>() {
                return Err(wasmtime::format_err!(
                    "cannot transfer non-companion owned resource across companion boundary"
                ));
            }
            let res = any
                .try_into_resource::<CompanionResource>(store.as_context_mut())
                .context("failed to take owned companion resource from caller")?;
            let proxy = store
                .data_mut()
                .table
                .delete(res)
                .context("owned companion resource not found in caller table")?;
            Ok(CompanionVal::OwnResource(OwnedEntryGuard::new(
                proxy.into_owned_entry()?,
            )))
        }
        (Type::Borrow(_), &Val::Resource(any)) => {
            if any.ty() != ResourceType::host::<CompanionResource>() {
                return Err(wasmtime::format_err!(
                    "cannot borrow non-companion resource across companion boundary"
                ));
            }
            let res = any
                .try_into_resource::<CompanionResource>(store.as_context_mut())
                .context("failed to lift borrowed companion resource from caller")?;
            let entry = Arc::clone(
                &store
                    .data()
                    .table
                    .get(&res)
                    .context("borrowed companion resource not found in caller table")?
                    .entry,
            );
            let guard = entry.acquire_borrow()?;
            Ok(CompanionVal::BorrowResource(entry, guard))
        }
        (Type::List(list), Val::List(vs)) => {
            let elem_ty = list.ty();
            let items = vs
                .iter()
                .map(|v| extract_val(store, v, &elem_ty))
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::List(items))
        }
        (Type::FixedLengthList(list), Val::FixedLengthList(vs)) => {
            let elem_ty = list.ty();
            let items = vs
                .iter()
                .map(|v| extract_val(store, v, &elem_ty))
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::FixedLengthList(items))
        }
        (Type::Map(map), Val::Map(entries)) => {
            let (key_ty, val_ty) = (map.key(), map.value());
            let items = entries
                .iter()
                .map(|(k, v)| {
                    Ok((
                        extract_val(store, k, &key_ty)?,
                        extract_val(store, v, &val_ty)?,
                    ))
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::Map(items))
        }
        (Type::Record(record), Val::Record(fields)) => {
            if record.fields().len() != fields.len() {
                return Err(wasmtime::format_err!(
                    "companion record field mismatch: declared {}, got {}",
                    record.fields().len(),
                    fields.len()
                ));
            }
            let items = record
                .fields()
                .zip(fields)
                .map(|(field, (name, v))| Ok((name.clone(), extract_val(store, v, &field.ty)?)))
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::Record(items))
        }
        (Type::Tuple(tuple), Val::Tuple(vs)) => {
            if tuple.types().len() != vs.len() {
                return Err(wasmtime::format_err!(
                    "companion tuple element mismatch: declared {}, got {}",
                    tuple.types().len(),
                    vs.len()
                ));
            }
            let items = tuple
                .types()
                .zip(vs)
                .map(|(t, v)| extract_val(store, v, &t))
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::Tuple(items))
        }
        (Type::Variant(variant), Val::Variant(name, payload)) => {
            let payload = match payload {
                Some(v) => {
                    let case_ty = variant
                        .cases()
                        .find(|case| case.name == name)
                        .and_then(|case| case.ty)
                        .with_context(|| {
                            format!("variant case '{name}' carries no payload type")
                        })?;
                    Some(Box::new(extract_val(store, v, &case_ty)?))
                }
                None => None,
            };
            Ok(CompanionVal::Variant(name.clone(), payload))
        }
        (Type::Option(option), Val::Option(payload)) => {
            let inner_ty = option.ty();
            let payload = match payload {
                Some(v) => Some(Box::new(extract_val(store, v, &inner_ty)?)),
                None => None,
            };
            Ok(CompanionVal::Option(payload))
        }
        (Type::Result(result), Val::Result(res)) => match res {
            Ok(Some(v)) => {
                let ok_ty = result.ok().context("result `ok` carries no payload type")?;
                Ok(CompanionVal::Result(Ok(Some(Box::new(extract_val(
                    store, v, &ok_ty,
                )?)))))
            }
            Ok(None) => Ok(CompanionVal::Result(Ok(None))),
            Err(Some(v)) => {
                let err_ty = result
                    .err()
                    .context("result `err` carries no payload type")?;
                Ok(CompanionVal::Result(Err(Some(Box::new(extract_val(
                    store, v, &err_ty,
                )?)))))
            }
            Err(None) => Ok(CompanionVal::Result(Err(None))),
        },
        _ => Err(wasmtime::format_err!(
            "unsupported handle type across companion boundary"
        )),
    }
}

pub(super) fn inject_param_into_callee(
    store: &mut StoreContextMut<'_, SharedCtx>,
    callee_id: &Arc<str>,
    owned_resources: &Arc<Mutex<HashMap<u64, ResourceAny>>>,
    val: CompanionVal,
    borrow_guards: &mut Vec<BorrowGuard>,
    temp_entries: &mut Vec<Resource<CompanionResource>>,
) -> wasmtime::Result<Val> {
    match val {
        CompanionVal::Plain(v) => Ok(v),
        CompanionVal::Relocated(value) => {
            crate::engine::store::relocate::inject(store.as_context_mut(), value)
        }
        CompanionVal::List(vs) => Ok(Val::List(
            vs.into_iter()
                .map(|v| {
                    inject_param_into_callee(
                        store,
                        callee_id,
                        owned_resources,
                        v,
                        borrow_guards,
                        temp_entries,
                    )
                })
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::FixedLengthList(vs) => Ok(Val::FixedLengthList(
            vs.into_iter()
                .map(|v| {
                    inject_param_into_callee(
                        store,
                        callee_id,
                        owned_resources,
                        v,
                        borrow_guards,
                        temp_entries,
                    )
                })
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Map(entries) => Ok(Val::Map(
            entries
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        inject_param_into_callee(
                            store,
                            callee_id,
                            owned_resources,
                            k,
                            borrow_guards,
                            temp_entries,
                        )?,
                        inject_param_into_callee(
                            store,
                            callee_id,
                            owned_resources,
                            v,
                            borrow_guards,
                            temp_entries,
                        )?,
                    ))
                })
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Record(fields) => Ok(Val::Record(
            fields
                .into_iter()
                .map(|(name, v)| {
                    Ok((
                        name,
                        inject_param_into_callee(
                            store,
                            callee_id,
                            owned_resources,
                            v,
                            borrow_guards,
                            temp_entries,
                        )?,
                    ))
                })
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Tuple(vs) => Ok(Val::Tuple(
            vs.into_iter()
                .map(|v| {
                    inject_param_into_callee(
                        store,
                        callee_id,
                        owned_resources,
                        v,
                        borrow_guards,
                        temp_entries,
                    )
                })
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Variant(name, payload) => {
            let payload = match payload {
                Some(v) => Some(Box::new(inject_param_into_callee(
                    store,
                    callee_id,
                    owned_resources,
                    *v,
                    borrow_guards,
                    temp_entries,
                )?)),
                None => None,
            };
            Ok(Val::Variant(name, payload))
        }
        CompanionVal::Option(payload) => {
            let payload = match payload {
                Some(v) => Some(Box::new(inject_param_into_callee(
                    store,
                    callee_id,
                    owned_resources,
                    *v,
                    borrow_guards,
                    temp_entries,
                )?)),
                None => None,
            };
            Ok(Val::Option(payload))
        }
        CompanionVal::Result(res) => match res {
            Ok(Some(v)) => Ok(Val::Result(Ok(Some(Box::new(inject_param_into_callee(
                store,
                callee_id,
                owned_resources,
                *v,
                borrow_guards,
                temp_entries,
            )?))))),
            Ok(None) => Ok(Val::Result(Ok(None))),
            Err(Some(v)) => Ok(Val::Result(Err(Some(Box::new(inject_param_into_callee(
                store,
                callee_id,
                owned_resources,
                *v,
                borrow_guards,
                temp_entries,
            )?))))),
            Err(None) => Ok(Val::Result(Err(None))),
        },
        CompanionVal::OwnResource(guard) => {
            let entry = guard
                .disarm()
                .context("owned companion resource was already consumed")?;
            if entry.owner_component_id == *callee_id {
                let real = owned_resources
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&entry.resource_id)
                    .with_context(|| {
                        format!(
                            "companion resource '{}' not found in owner",
                            entry.resource_id
                        )
                    })?;
                Ok(Val::Resource(real))
            } else {
                let res = store
                    .data_mut()
                    .table
                    .push(CompanionResource { entry, owned: true })
                    .context("failed to push owned companion resource proxy")?;
                Ok(Val::Resource(
                    res.try_into_resource_any(store.as_context_mut())?,
                ))
            }
        }
        CompanionVal::BorrowResource(entry, guard) => {
            borrow_guards.push(guard);
            if entry.owner_component_id == *callee_id {
                let real = owned_resources
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&entry.resource_id)
                    .copied()
                    .with_context(|| {
                        format!(
                            "companion resource '{}' not found in owner",
                            entry.resource_id
                        )
                    })?;
                Ok(Val::Resource(real))
            } else {
                let res = store
                    .data_mut()
                    .table
                    .push(CompanionResource {
                        entry,
                        owned: false,
                    })
                    .context("failed to push borrowed companion resource proxy")?;
                let borrow = Resource::<CompanionResource>::new_borrow(res.rep());
                temp_entries.push(res);
                Ok(Val::Resource(
                    borrow.try_into_resource_any(store.as_context_mut())?,
                ))
            }
        }
    }
}

pub(super) fn extract_callee_results(
    store: &mut StoreContextMut<'_, SharedCtx>,
    callee_id: &Arc<str>,
    owner_tx: &mpsc::UnboundedSender<CompanionCommand>,
    owned_resources: &Arc<Mutex<HashMap<u64, ResourceAny>>>,
    next_resource_id: &Arc<AtomicU64>,
    vals: Vec<Val>,
    result_tys: &[Type],
) -> wasmtime::Result<Vec<CompanionVal>> {
    if vals.len() != result_tys.len() {
        return Err(wasmtime::format_err!(
            "companion result arity mismatch: {} values vs {} result types",
            vals.len(),
            result_tys.len()
        ));
    }
    vals.into_iter()
        .zip(result_tys)
        .map(|(val, ty)| {
            extract_callee_result(
                store,
                callee_id,
                owner_tx,
                owned_resources,
                next_resource_id,
                val,
                ty,
            )
        })
        .collect()
}

fn extract_callee_result(
    store: &mut StoreContextMut<'_, SharedCtx>,
    callee_id: &Arc<str>,
    owner_tx: &mpsc::UnboundedSender<CompanionCommand>,
    owned_resources: &Arc<Mutex<HashMap<u64, ResourceAny>>>,
    next_resource_id: &Arc<AtomicU64>,
    val: Val,
    ty: &Type,
) -> wasmtime::Result<CompanionVal> {
    if !carries_cross_store_handle(ty) {
        return Ok(CompanionVal::Plain(val));
    }
    if matches!(ty, Type::Stream(_) | Type::Future(_)) {
        // Both stores remain driven by their owning event loops, so the pump
        // does not need an additional task to retain either store until drain.
        let relocated = crate::engine::store::relocate::extract(
            store.as_context_mut(),
            &val,
            ty,
            &mut Vec::new(),
        )?;
        return Ok(CompanionVal::Relocated(relocated));
    }
    match (ty, val) {
        (Type::Own(_), Val::Resource(any)) => {
            if any.ty() == ResourceType::host::<CompanionResource>() {
                let res = any
                    .try_into_resource::<CompanionResource>(store.as_context_mut())
                    .context("failed to take returned companion resource proxy")?;
                let proxy = store
                    .data_mut()
                    .table
                    .delete(res)
                    .context("returned companion resource proxy not found in table")?;
                Ok(CompanionVal::OwnResource(OwnedEntryGuard::new(
                    proxy.into_owned_entry()?,
                )))
            } else {
                let resource_id = next_resource_id.fetch_add(1, Ordering::Relaxed);
                owned_resources
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(resource_id, any);
                let entry = Arc::new(CompanionResourceEntry::new(
                    callee_id.clone(),
                    resource_id,
                    owner_tx.clone(),
                ));
                Ok(CompanionVal::OwnResource(OwnedEntryGuard::new(entry)))
            }
        }
        (Type::List(list), Val::List(vs)) => {
            let elem_ty = list.ty();
            let items = vs
                .into_iter()
                .map(|v| {
                    extract_callee_result(
                        store,
                        callee_id,
                        owner_tx,
                        owned_resources,
                        next_resource_id,
                        v,
                        &elem_ty,
                    )
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::List(items))
        }
        (Type::FixedLengthList(list), Val::FixedLengthList(vs)) => {
            let elem_ty = list.ty();
            let items = vs
                .into_iter()
                .map(|v| {
                    extract_callee_result(
                        store,
                        callee_id,
                        owner_tx,
                        owned_resources,
                        next_resource_id,
                        v,
                        &elem_ty,
                    )
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::FixedLengthList(items))
        }
        (Type::Map(map), Val::Map(entries)) => {
            let (key_ty, val_ty) = (map.key(), map.value());
            let items = entries
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        extract_callee_result(
                            store,
                            callee_id,
                            owner_tx,
                            owned_resources,
                            next_resource_id,
                            k,
                            &key_ty,
                        )?,
                        extract_callee_result(
                            store,
                            callee_id,
                            owner_tx,
                            owned_resources,
                            next_resource_id,
                            v,
                            &val_ty,
                        )?,
                    ))
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::Map(items))
        }
        (Type::Record(record), Val::Record(fields)) => {
            if record.fields().len() != fields.len() {
                return Err(wasmtime::format_err!(
                    "companion record result mismatch: declared {}, got {}",
                    record.fields().len(),
                    fields.len()
                ));
            }
            let items = record
                .fields()
                .zip(fields)
                .map(|(field, (name, v))| {
                    Ok((
                        name,
                        extract_callee_result(
                            store,
                            callee_id,
                            owner_tx,
                            owned_resources,
                            next_resource_id,
                            v,
                            &field.ty,
                        )?,
                    ))
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::Record(items))
        }
        (Type::Tuple(tuple), Val::Tuple(vs)) => {
            if tuple.types().len() != vs.len() {
                return Err(wasmtime::format_err!(
                    "companion tuple result mismatch: declared {}, got {}",
                    tuple.types().len(),
                    vs.len()
                ));
            }
            let items = tuple
                .types()
                .zip(vs)
                .map(|(t, v)| {
                    extract_callee_result(
                        store,
                        callee_id,
                        owner_tx,
                        owned_resources,
                        next_resource_id,
                        v,
                        &t,
                    )
                })
                .collect::<wasmtime::Result<_>>()?;
            Ok(CompanionVal::Tuple(items))
        }
        (Type::Variant(variant), Val::Variant(name, payload)) => {
            let payload = match payload {
                Some(v) => {
                    let case_ty = variant
                        .cases()
                        .find(|case| case.name == name)
                        .and_then(|case| case.ty)
                        .with_context(|| {
                            format!("variant case '{name}' carries no payload type")
                        })?;
                    Some(Box::new(extract_callee_result(
                        store,
                        callee_id,
                        owner_tx,
                        owned_resources,
                        next_resource_id,
                        *v,
                        &case_ty,
                    )?))
                }
                None => None,
            };
            Ok(CompanionVal::Variant(name, payload))
        }
        (Type::Option(option), Val::Option(payload)) => {
            let inner_ty = option.ty();
            let payload = match payload {
                Some(v) => Some(Box::new(extract_callee_result(
                    store,
                    callee_id,
                    owner_tx,
                    owned_resources,
                    next_resource_id,
                    *v,
                    &inner_ty,
                )?)),
                None => None,
            };
            Ok(CompanionVal::Option(payload))
        }
        (Type::Result(result), Val::Result(res)) => match res {
            Ok(Some(v)) => {
                let ok_ty = result.ok().context("result `ok` carries no payload type")?;
                Ok(CompanionVal::Result(Ok(Some(Box::new(
                    extract_callee_result(
                        store,
                        callee_id,
                        owner_tx,
                        owned_resources,
                        next_resource_id,
                        *v,
                        &ok_ty,
                    )?,
                )))))
            }
            Ok(None) => Ok(CompanionVal::Result(Ok(None))),
            Err(Some(v)) => {
                let err_ty = result
                    .err()
                    .context("result `err` carries no payload type")?;
                Ok(CompanionVal::Result(Err(Some(Box::new(
                    extract_callee_result(
                        store,
                        callee_id,
                        owner_tx,
                        owned_resources,
                        next_resource_id,
                        *v,
                        &err_ty,
                    )?,
                )))))
            }
            Err(None) => Ok(CompanionVal::Result(Err(None))),
        },
        _ => Err(wasmtime::format_err!(
            "unsupported result handle type across companion boundary"
        )),
    }
}

pub(super) fn inject_results(
    store: &mut StoreContextMut<'_, SharedCtx>,
    vals: Vec<CompanionVal>,
    results: &mut [Val],
) -> wasmtime::Result<()> {
    for (i, val) in vals.into_iter().enumerate() {
        let slot = results
            .get_mut(i)
            .context("companion result index out of bounds")?;
        *slot = inject_result_val(store, val)?;
    }
    Ok(())
}

fn inject_result_val(
    store: &mut StoreContextMut<'_, SharedCtx>,
    val: CompanionVal,
) -> wasmtime::Result<Val> {
    match val {
        CompanionVal::Plain(v) => Ok(v),
        CompanionVal::Relocated(value) => {
            crate::engine::store::relocate::inject(store.as_context_mut(), value)
        }
        CompanionVal::List(vs) => Ok(Val::List(
            vs.into_iter()
                .map(|v| inject_result_val(store, v))
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::FixedLengthList(vs) => Ok(Val::FixedLengthList(
            vs.into_iter()
                .map(|v| inject_result_val(store, v))
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Map(entries) => Ok(Val::Map(
            entries
                .into_iter()
                .map(|(k, v)| Ok((inject_result_val(store, k)?, inject_result_val(store, v)?)))
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Record(fields) => Ok(Val::Record(
            fields
                .into_iter()
                .map(|(name, v)| Ok((name, inject_result_val(store, v)?)))
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Tuple(vs) => Ok(Val::Tuple(
            vs.into_iter()
                .map(|v| inject_result_val(store, v))
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Variant(name, payload) => {
            let payload = match payload {
                Some(v) => Some(Box::new(inject_result_val(store, *v)?)),
                None => None,
            };
            Ok(Val::Variant(name, payload))
        }
        CompanionVal::Option(payload) => {
            let payload = match payload {
                Some(v) => Some(Box::new(inject_result_val(store, *v)?)),
                None => None,
            };
            Ok(Val::Option(payload))
        }
        CompanionVal::Result(res) => match res {
            Ok(Some(v)) => Ok(Val::Result(Ok(Some(Box::new(inject_result_val(
                store, *v,
            )?))))),
            Ok(None) => Ok(Val::Result(Ok(None))),
            Err(Some(v)) => Ok(Val::Result(Err(Some(Box::new(inject_result_val(
                store, *v,
            )?))))),
            Err(None) => Ok(Val::Result(Err(None))),
        },
        CompanionVal::OwnResource(guard) => {
            let entry = guard
                .disarm()
                .context("returned companion resource was already consumed")?;
            let res = store
                .data_mut()
                .table
                .push(CompanionResource { entry, owned: true })
                .context("failed to push returned companion resource proxy")?;
            Ok(Val::Resource(
                res.try_into_resource_any(store.as_context_mut())?,
            ))
        }
        CompanionVal::BorrowResource(_, _) => Err(wasmtime::format_err!(
            "cannot return a borrowed companion resource"
        )),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::engine::ctx::Ctx;
    use crate::engine::store::stream_pump;
    use wasmtime::component::{Component, FutureReader, types::ComponentItem};

    #[tokio::test]
    async fn companion_futures_transfer_in_both_directions() -> anyhow::Result<()> {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
        let mut config = wasmtime::Config::new();
        config
            .wasm_component_model(true)
            .wasm_component_model_async(true);
        let engine = wasmtime::Engine::new(&config)?;
        let component = Component::new(
            &engine,
            wat::parse_str(
                r#"(component
                (type $value (future u32))
                (import "f" (func (param "value" $value))))"#,
            )?,
        )?;
        let ComponentItem::ComponentFunc(function) = component
            .component_type()
            .imports(&engine)
            .next()
            .unwrap()
            .1
            .ty
        else {
            unreachable!()
        };
        let ty = function.params().next().unwrap().1;

        for returning in [false, true] {
            let ctx = || SharedCtx::new(Ctx::builder("test", "companion").build());
            let mut source = wasmtime::Store::new(&engine, ctx());
            let mut destination = wasmtime::Store::new(&engine, ctx());
            let reader = FutureReader::new(&mut source, async { Ok::<_, wasmtime::Error>(42u32) })?;
            let value = Val::Future(reader.try_into_future_any(&mut source)?);
            let (tx, _rx) = mpsc::unbounded_channel();
            let resources = Arc::new(Mutex::new(HashMap::new()));
            let sequence = Arc::new(AtomicU64::new(1));
            let callee_id = Arc::from("companion");
            let transferred = if returning {
                extract_callee_results(
                    &mut source.as_context_mut(),
                    &callee_id,
                    &tx,
                    &resources,
                    &sequence,
                    vec![value],
                    std::slice::from_ref(&ty),
                )?
                .pop()
                .unwrap()
            } else {
                extract_val(&mut source.as_context_mut(), &value, &ty)?
            };
            let mut borrows = Vec::new();
            let mut temporary = Vec::new();
            let value = if returning {
                inject_result_val(&mut destination.as_context_mut(), transferred)?
            } else {
                inject_param_into_callee(
                    &mut destination.as_context_mut(),
                    &callee_id,
                    &resources,
                    transferred,
                    &mut borrows,
                    &mut temporary,
                )?
            };
            let Val::Future(future) = value else {
                unreachable!()
            };
            let reader = FutureReader::<u32>::try_from_future_any(future)?;
            let (sink, received, _done) = stream_pump::future_channel();
            reader.pipe(&mut destination, sink)?;
            let (stop, stopped) = oneshot::channel();
            let (source_result, destination_result) =
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    tokio::join!(
                        source.run_concurrent(async |_| {
                            let _ = stopped.await;
                        }),
                        destination.run_concurrent(async |_| {
                            let value = received.await;
                            let _ = stop.send(());
                            value
                        }),
                    )
                })
                .await?;
            source_result?;
            assert_eq!(destination_result??, 42);
        }
        Ok(())
    }
}
