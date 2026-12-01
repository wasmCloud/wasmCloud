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

pub(super) fn extract_val(
    store: &mut StoreContextMut<'_, SharedCtx>,
    val: &Val,
    ty: &Type,
) -> wasmtime::Result<CompanionVal> {
    if !carries_cross_store_handle(ty) {
        return Ok(CompanionVal::Plain(val.clone()));
    }
    if let Val::Resource(any) = val
        && any.ty() != ResourceType::host::<CompanionResource>()
        && (store.data().resource_registry.is_some()
            || any.ty() == crate::engine::store::resource_bridge::proxy_resource_type())
    {
        return crate::engine::store::relocate::extract(
            store.as_context_mut(),
            val,
            ty,
            &mut Vec::new(),
        )
        .map(CompanionVal::Relocated);
    }
    if matches!(ty, Type::Own(_) | Type::Stream(_) | Type::Future(_))
        && let Some(owner) = store.data().payload_owner.clone()
    {
        // A companion can produce arguments for another callee as well as
        // results for its caller. Both need the same ownership and drain leases.
        return extract_callee_result(
            store,
            &owner.id,
            &owner.endpoint,
            &owner.resources,
            &owner.sequence,
            val.clone(),
            ty,
        );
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
    let belongs_to_store = |entry: &CompanionResourceEntry| -> wasmtime::Result<bool> {
        let owner = store
            .data()
            .payload_owner
            .as_ref()
            .and_then(|o| o.endpoint.upgrade())
            .context("resource owner retired")?;
        if !Weak::ptr_eq(&entry.owner.deployment, &owner.deployment) {
            wasmtime::bail!("callback resource belongs to another workload deployment");
        }
        let same_store = Arc::ptr_eq(&entry.owner, &owner);
        if !same_store && entry.owner_component_id == *callee_id {
            wasmtime::bail!("resource belongs to a previous store incarnation");
        }
        Ok(same_store)
    };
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
            let same_owner =
                belongs_to_store(guard.0.as_deref().context("missing owned resource")?)?;
            let entry = guard
                .disarm()
                .context("owned companion resource was already consumed")?;
            if same_owner {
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
            if belongs_to_store(&entry)? {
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
    owner: &Weak<CompanionEndpoint>,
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
                owner,
                owned_resources,
                next_resource_id,
                val,
                ty,
            )
        })
        .collect()
}

pub(super) fn extract_callee_result(
    store: &mut StoreContextMut<'_, SharedCtx>,
    callee_id: &Arc<str>,
    owner: &Weak<CompanionEndpoint>,
    owned_resources: &Arc<Mutex<HashMap<u64, ResourceAny>>>,
    next_resource_id: &Arc<AtomicU64>,
    val: Val,
    ty: &Type,
) -> wasmtime::Result<CompanionVal> {
    if !carries_cross_store_handle(ty) {
        return Ok(CompanionVal::Plain(val));
    }
    if let Val::Resource(any) = &val
        && any.ty() == crate::engine::store::resource_bridge::proxy_resource_type()
    {
        return crate::engine::store::relocate::extract(
            store.as_context_mut(),
            &val,
            ty,
            &mut Vec::new(),
        )
        .map(CompanionVal::Relocated);
    }
    if matches!(ty, Type::Stream(_) | Type::Future(_)) {
        // An outstanding result pump leases the producer store until drain.
        let mut dones = Vec::new();
        let relocated =
            crate::engine::store::relocate::extract(store.as_context_mut(), &val, ty, &mut dones)?;
        let endpoint = owner
            .upgrade()
            .context("companion endpoint retired during stream transfer")?;
        for done in dones {
            endpoint.retain_until(done);
        }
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
                    owner
                        .upgrade()
                        .context("companion endpoint retired during resource transfer")?,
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
                        owner,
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
                        owner,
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
                            owner,
                            owned_resources,
                            next_resource_id,
                            k,
                            &key_ty,
                        )?,
                        extract_callee_result(
                            store,
                            callee_id,
                            owner,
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
                            owner,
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
                        owner,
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
                        owner,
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
                    owner,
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
                        owner,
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
                        owner,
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

pub(super) fn inject_result_val(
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
#[path = "values_tests.rs"]
mod tests;
