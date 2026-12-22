//! Resource-aware value transfer between a caller and its companion stores.

use super::*;
use wasmtime_wasi_io::streams::{DynInputStream, DynOutputStream};

fn try_take_owned_native_stream(
    store: &mut StoreContextMut<'_, SharedCtx>,
    any: ResourceAny,
) -> wasmtime::Result<Option<CompanionVal>> {
    if !any.owned() {
        return Ok(None);
    }
    if any.ty() == ResourceType::host::<DynInputStream>() {
        let res = any.try_into_resource::<DynInputStream>(store.as_context_mut())?;
        let stream = store
            .data_mut()
            .table
            .delete(res)
            .context("owned native input stream not found in table")?;
        return Ok(Some(CompanionVal::OwnNativeInputStream(stream)));
    }
    if any.ty() == ResourceType::host::<DynOutputStream>() {
        let res = any.try_into_resource::<DynOutputStream>(store.as_context_mut())?;
        let stream = store
            .data_mut()
            .table
            .delete(res)
            .context("owned native output stream not found in table")?;
        return Ok(Some(CompanionVal::OwnNativeOutputStream(stream)));
    }
    Ok(None)
}

fn visit_handles(value: &Val, visit: &mut dyn FnMut(&Val)) {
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

/// Release handles lifted from a plugin when no workload accepts the call.
#[cfg(feature = "host-component-plugins")]
pub(crate) async fn drop_unrouted_handles(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
) -> wasmtime::Result<()> {
    let mut resources = Vec::new();
    let mut first_error = None;
    accessor.with(|mut access| {
        for value in params {
            visit_handles(value, &mut |value| {
                let result = match value {
                    Val::Resource(any) => {
                        resources.push(*any);
                        return;
                    }
                    Val::Stream(stream) => stream.clone().close(&mut access),
                    Val::Future(future) => future.clone().close(&mut access),
                    _ => return,
                };
                if let Err(error) = result {
                    first_error.get_or_insert(error);
                }
            });
        }
    });
    for result in futures::future::join_all(
        resources
            .into_iter()
            .map(|resource| resource.resource_drop_concurrent(accessor)),
    )
    .await
    {
        if let Err(error) = result {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[derive(Default)]
pub(crate) struct CapturedResources {
    proxies: std::collections::VecDeque<(ResourceAny, CompanionVal)>,
    pub(crate) extracted_handles: usize,
    plugin_loans: Vec<(u64, tokio::sync::oneshot::Receiver<()>)>,
}

impl CapturedResources {
    pub(crate) async fn finish_loans(
        &mut self,
        accessor: &Accessor<SharedCtx>,
    ) -> wasmtime::Result<()> {
        if self.plugin_loans.is_empty() {
            return Ok(());
        }
        let revoked = accessor.with(|mut access| {
            let registry = access.data_mut().resource_registry.as_mut();
            let Some(registry) = registry else {
                return Err(wasmtime::format_err!("callback borrow registry missing"));
            };
            Ok(self
                .plugin_loans
                .drain(..)
                .map(|(id, drained)| (registry.revoke(id), drained))
                .collect::<Vec<_>>())
        })?;
        let mut first_error = None;
        for (real, drained) in revoked {
            let _ = drained.await;
            let result = match real {
                Some(real) => real.resource_drop_concurrent(accessor).await,
                None => Err(wasmtime::format_err!(
                    "callback borrow missing from its source store"
                )),
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// On a failed callback, only the unconsumed suffix still belongs to the plugin.
    #[cfg(feature = "host-component-plugins")]
    pub(crate) async fn release_remaining(
        &mut self,
        accessor: &Accessor<SharedCtx>,
        params: &[Val],
    ) -> wasmtime::Result<()> {
        let mut skip = self.extracted_handles;
        let mut pending = Vec::new();
        for val in params {
            visit_handles(val, &mut |leaf| {
                if !crate::engine::store::relocate::counts_extracted_handle(leaf) {
                    return;
                }
                if skip == 0 {
                    pending.push(leaf.clone());
                } else {
                    skip -= 1;
                }
            });
        }
        drop_unrouted_handles(accessor, &pending).await
    }

    /// Release Wasmtime's lifted borrow slots before a callback can suspend.
    /// Ownership and borrow guards in transit are released even if routing fails.
    pub(crate) fn capture(
        store: &mut StoreContextMut<'_, SharedCtx>,
        params: &[Val],
    ) -> wasmtime::Result<Self> {
        Self::capture_handles(params, |any| {
            if any.ty() == ResourceType::host::<CompanionResource>() {
                take_proxy(store, any).map(Some)
            } else {
                Ok(None)
            }
        })
    }

    pub(super) fn capture_sync(
        lender: &mut native_stream::Lender<'_>,
        params: &[Val],
    ) -> wasmtime::Result<Self> {
        Self::capture_handles(params, |any| {
            if any.ty() == ResourceType::host::<CompanionResource>() {
                take_proxy(&mut lender.store, any).map(Some)
            } else {
                Ok(lender.capture(any)?.map(CompanionVal::NativeBorrow))
            }
        })
    }

    fn capture_handles(
        params: &[Val],
        mut capture: impl FnMut(ResourceAny) -> wasmtime::Result<Option<CompanionVal>>,
    ) -> wasmtime::Result<Self> {
        let mut resources = Self::default();
        let mut first_error = None;
        for value in params {
            visit_handles(value, &mut |value| {
                if let Val::Resource(any) = value {
                    match capture(*any) {
                        Ok(Some(v)) => resources.proxies.push_back((*any, v)),
                        Ok(None) => {}
                        Err(error) => {
                            first_error.get_or_insert(error);
                        }
                    }
                }
            });
        }
        first_error.map_or(Ok(resources), Err)
    }

    pub(super) fn extract_params(
        &mut self,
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
            out.push(self.extract_val(store, val, ty)?);
        }
        Ok(out)
    }

    pub(super) fn extract_val(
        &mut self,
        store: &mut StoreContextMut<'_, SharedCtx>,
        val: &Val,
        ty: &Type,
    ) -> wasmtime::Result<CompanionVal> {
        let extracted = self.extract_value(store, val, ty)?;
        // Companion proxies were consumed at capture time. The other leaves
        // transfer in traversal order, including inside records and variants.
        if crate::engine::store::relocate::counts_extracted_handle(val) {
            self.extracted_handles += 1;
        }
        Ok(extracted)
    }

    fn extract_value(
        &mut self,
        store: &mut StoreContextMut<'_, SharedCtx>,
        val: &Val,
        ty: &Type,
    ) -> wasmtime::Result<CompanionVal> {
        if let Val::Resource(any) = val
            && let Some((captured, _)) = self.proxies.front()
            && captured == any
        {
            return self
                .proxies
                .pop_front()
                .map(|(_, v)| v)
                .context("missing captured resource");
        }
        if !carries_cross_store_handle(ty) {
            return Ok(CompanionVal::Plain(val.clone()));
        }
        if let Val::Resource(any) = val
            && let Some(owned_stream) = try_take_owned_native_stream(store, *any)?
        {
            return Ok(owned_stream);
        }
        if let (Val::Resource(any), Type::Borrow(_)) = (val, ty)
            && any.ty() != ResourceType::host::<CompanionResource>()
            && any.ty() != crate::engine::store::resource_bridge::proxy_resource_type()
            && let Some(registry) = store.data_mut().resource_registry.as_mut()
        {
            let (proxy, drained) = registry.lend(*any);
            self.plugin_loans.push((proxy.proxy_id, drained));
            return Ok(CompanionVal::Relocated(
                crate::engine::store::relocate::Relocated::Resource {
                    proxy,
                    owned: false,
                },
            ));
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
        if matches!(
            ty,
            Type::Own(_) | Type::Stream(_) | Type::Future(_) | Type::ErrorContext
        ) && let Some(owner) = store.data().payload_owner.clone()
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
        if matches!(ty, Type::Stream(_) | Type::Future(_) | Type::ErrorContext) {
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
            (Type::Own(_) | Type::Borrow(_), Val::Resource(any))
                if any.ty() == ResourceType::host::<CompanionResource>() =>
            {
                take_proxy(store, *any)
            }
            (Type::List(list), Val::List(vs)) => {
                let elem_ty = list.ty();
                let items = vs
                    .iter()
                    .map(|v| self.extract_val(store, v, &elem_ty))
                    .collect::<wasmtime::Result<_>>()?;
                Ok(CompanionVal::List(items))
            }
            (Type::FixedLengthList(list), Val::FixedLengthList(vs)) => {
                let elem_ty = list.ty();
                let items = vs
                    .iter()
                    .map(|v| self.extract_val(store, v, &elem_ty))
                    .collect::<wasmtime::Result<_>>()?;
                Ok(CompanionVal::FixedLengthList(items))
            }
            (Type::Map(map), Val::Map(entries)) => {
                let (key_ty, val_ty) = (map.key(), map.value());
                let items = entries
                    .iter()
                    .map(|(k, v)| {
                        Ok((
                            self.extract_val(store, k, &key_ty)?,
                            self.extract_val(store, v, &val_ty)?,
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
                    .map(|(field, (name, v))| {
                        Ok((name.clone(), self.extract_val(store, v, &field.ty)?))
                    })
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
                    .map(|(t, v)| self.extract_val(store, v, &t))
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
                        Some(Box::new(self.extract_val(store, v, &case_ty)?))
                    }
                    None => None,
                };
                Ok(CompanionVal::Variant(name.clone(), payload))
            }
            (Type::Option(option), Val::Option(payload)) => {
                let inner_ty = option.ty();
                let payload = match payload {
                    Some(v) => Some(Box::new(self.extract_val(store, v, &inner_ty)?)),
                    None => None,
                };
                Ok(CompanionVal::Option(payload))
            }
            (Type::Result(result), Val::Result(res)) => match res {
                Ok(Some(v)) => {
                    let ok_ty = result.ok().context("result `ok` carries no payload type")?;
                    Ok(CompanionVal::Result(Ok(Some(Box::new(
                        self.extract_val(store, v, &ok_ty)?,
                    )))))
                }
                Ok(None) => Ok(CompanionVal::Result(Ok(None))),
                Err(Some(v)) => {
                    let err_ty = result
                        .err()
                        .context("result `err` carries no payload type")?;
                    Ok(CompanionVal::Result(Err(Some(Box::new(
                        self.extract_val(store, v, &err_ty)?,
                    )))))
                }
                Err(None) => Ok(CompanionVal::Result(Err(None))),
            },
            _ => Err(wasmtime::format_err!(
                "unsupported handle type across companion boundary"
            )),
        }
    }
}

fn take_proxy(
    store: &mut StoreContextMut<'_, SharedCtx>,
    any: ResourceAny,
) -> wasmtime::Result<CompanionVal> {
    if any.owned() {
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
    } else {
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
}

pub(super) fn inject_param_into_callee(
    store: &mut StoreContextMut<'_, SharedCtx>,
    callee_id: &Arc<str>,
    owned_resources: &Arc<Mutex<HashMap<u64, ResourceAny>>>,
    val: CompanionVal,
    prepared: &mut PreparedArguments,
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
        CompanionVal::NativeBorrow(loan) => {
            loan.install(store, &mut prepared.native).map(Val::Resource)
        }
        CompanionVal::OwnNativeInputStream(stream) => {
            let res = store
                .data_mut()
                .table
                .push(stream)
                .context("failed to push owned native input stream into callee table")?;
            let rep = res.rep();
            match res.try_into_resource_any(store.as_context_mut()) {
                Ok(any) => {
                    prepared.native_input_streams.push(any);
                    Ok(Val::Resource(any))
                }
                Err(error) => {
                    let _ = store.data_mut().table.delete(Resource::<
                        wasmtime_wasi_io::streams::DynInputStream,
                    >::new_own(rep));
                    Err(error)
                }
            }
        }
        CompanionVal::OwnNativeOutputStream(stream) => {
            let res = store
                .data_mut()
                .table
                .push(stream)
                .context("failed to push owned native output stream into callee table")?;
            let rep = res.rep();
            match res.try_into_resource_any(store.as_context_mut()) {
                Ok(any) => {
                    prepared.native_output_streams.push(any);
                    Ok(Val::Resource(any))
                }
                Err(error) => {
                    let _ = store.data_mut().table.delete(Resource::<
                        wasmtime_wasi_io::streams::DynOutputStream,
                    >::new_own(rep));
                    Err(error)
                }
            }
        }
        CompanionVal::Relocated(crate::engine::store::relocate::Relocated::Resource {
            proxy,
            owned: false,
        }) if store.data().resource_registry.is_none() => {
            let slot = store.data_mut().table.push(proxy)?;
            let borrow =
                Resource::<crate::engine::store::resource_bridge::ProxyResource>::new_borrow(
                    slot.rep(),
                );
            prepared.plugin_slots.push(slot);
            Ok(Val::Resource(
                borrow.try_into_resource_any(store.as_context_mut())?,
            ))
        }
        CompanionVal::Relocated(value) => {
            let val = crate::engine::store::relocate::inject(store.as_context_mut(), value)?;
            visit_handles(&val, &mut |handle| match handle {
                Val::Stream(_) | Val::Future(_) => {
                    prepared.readers.push(handle.clone());
                }
                Val::Resource(any) if any.owned() => {
                    prepared.relocated_resources.push(*any);
                }
                _ => {}
            });
            Ok(val)
        }
        CompanionVal::List(vs) => Ok(Val::List(
            vs.into_iter()
                .map(|v| inject_param_into_callee(store, callee_id, owned_resources, v, prepared))
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::FixedLengthList(vs) => Ok(Val::FixedLengthList(
            vs.into_iter()
                .map(|v| inject_param_into_callee(store, callee_id, owned_resources, v, prepared))
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Map(entries) => Ok(Val::Map(
            entries
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        inject_param_into_callee(store, callee_id, owned_resources, k, prepared)?,
                        inject_param_into_callee(store, callee_id, owned_resources, v, prepared)?,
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
                        inject_param_into_callee(store, callee_id, owned_resources, v, prepared)?,
                    ))
                })
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Tuple(vs) => Ok(Val::Tuple(
            vs.into_iter()
                .map(|v| inject_param_into_callee(store, callee_id, owned_resources, v, prepared))
                .collect::<wasmtime::Result<_>>()?,
        )),
        CompanionVal::Variant(name, payload) => {
            let payload = match payload {
                Some(v) => Some(Box::new(inject_param_into_callee(
                    store,
                    callee_id,
                    owned_resources,
                    *v,
                    prepared,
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
                    prepared,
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
                prepared,
            )?))))),
            Ok(None) => Ok(Val::Result(Ok(None))),
            Err(Some(v)) => Ok(Val::Result(Err(Some(Box::new(inject_param_into_callee(
                store,
                callee_id,
                owned_resources,
                *v,
                prepared,
            )?))))),
            Err(None) => Ok(Val::Result(Err(None))),
        },
        CompanionVal::OwnResource(guard) => {
            let same_owner =
                belongs_to_store(guard.0.as_deref().context("missing owned resource")?)?;
            if same_owner {
                let entry = guard
                    .0
                    .as_ref()
                    .context("owned companion resource was already consumed")?;
                let real = owned_resources
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&entry.resource_id)
                    .copied()
                    .context("companion resource not found in owner")?;
                prepared.owners.push(guard);
                Ok(Val::Resource(real))
            } else {
                let entry = guard
                    .disarm()
                    .context("owned companion resource was already consumed")?;
                let proxy = store
                    .data_mut()
                    .table
                    .push(CompanionResource { entry, owned: true })?;
                let rep = proxy.rep();
                match proxy.try_into_resource_any(store.as_context_mut()) {
                    Ok(any) => {
                        prepared.proxies.push(any);
                        Ok(Val::Resource(any))
                    }
                    Err(error) => {
                        store
                            .data_mut()
                            .table
                            .delete(Resource::<CompanionResource>::new_own(rep))?;
                        Err(error)
                    }
                }
            }
        }
        CompanionVal::BorrowResource(entry, guard) => {
            prepared.borrows.push(guard);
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
                prepared.temporary.push(res);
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
        && let Some(owned_stream) = try_take_owned_native_stream(store, *any)?
    {
        return Ok(owned_stream);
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
    if matches!(ty, Type::Stream(_) | Type::Future(_) | Type::ErrorContext) {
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

/// Verify that companion values match the receiving signature arity.
pub(super) async fn prepare_values(
    _accessor: &Accessor<SharedCtx>,
    values: &mut [CompanionVal],
    types: &[Type],
) -> wasmtime::Result<()> {
    if values.len() != types.len() {
        wasmtime::bail!("companion value count differs from its signature");
    }
    Ok(())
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
        CompanionVal::NativeBorrow(_) => {
            wasmtime::bail!("a borrowed native stream cannot be returned")
        }
        CompanionVal::OwnNativeInputStream(stream) => {
            let res = store
                .data_mut()
                .table
                .push(stream)
                .context("failed to push returned native input stream into caller table")?;
            Ok(Val::Resource(
                res.try_into_resource_any(store.as_context_mut())?,
            ))
        }
        CompanionVal::OwnNativeOutputStream(stream) => {
            let res = store
                .data_mut()
                .table
                .push(stream)
                .context("failed to push returned native output stream into caller table")?;
            Ok(Val::Resource(
                res.try_into_resource_any(store.as_context_mut())?,
            ))
        }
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
