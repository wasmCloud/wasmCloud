//! Resource-bearing plugin callbacks on the workload's running service instance.
use super::*;
use crate::engine::{dispatch, linked_call::ServiceExportCall};
use wasmtime::component::Instance;

/// The service owns its store independently of outstanding proxies. Its store
/// loop processes resource drops, including drops between incoming calls.
fn owner(
    accessor: &Accessor<SharedCtx>,
    id: &Arc<str>,
    call: &ServiceExportCall,
) -> wasmtime::Result<PayloadOwner> {
    if let Some(owner) = accessor.with(|mut access| access.data_mut().payload_owner.clone()) {
        return Ok(owner);
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let endpoint = Arc::new(CompanionEndpoint {
        tx: Box::new(tx),
        task: None,
        failure: None,
        in_flight: Arc::default(),
        deployment: call.components.clone(),
    });
    let owner = PayloadOwner {
        id: id.clone(),
        endpoint: Arc::downgrade(&endpoint),
        resources: Arc::default(),
        sequence: Arc::new(AtomicU64::new(1)),
    };
    let resources = owner.resources.clone();
    accessor.spawn(async move |accessor| {
        while let Some(CompanionCommand::DropResource { resource_id, .. }) = rx.recv().await {
            let resource = resources
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&resource_id);
            if let Some(resource) = resource {
                accessor.spawn(async move |accessor| {
                    crate::engine::abandon::drop_resource_bounded(
                        accessor,
                        resource,
                        "service destructor",
                    )
                    .await
                })?;
            }
        }
        Ok(())
    })?;
    accessor.with(|mut access| {
        access.data_mut().payload_owner = Some(owner.clone());
        access.data_mut().service_resource_endpoint = Some(endpoint);
    });
    Ok(owner)
}

struct ResourceCall {
    invocation: LinkedExportInvocation,
    service: Arc<ServiceExportCall>,
    ready: oneshot::Sender<()>,
    args: oneshot::Receiver<Vec<CompanionVal>>,
    reply: oneshot::Sender<wasmtime::Result<Vec<CompanionVal>>>,
}

impl dispatch::GuestCall for ResourceCall {
    fn describe(&self) -> &str {
        &self.invocation.export_name
    }
    fn call<'a>(
        self: Box<Self>,
        accessor: &'a Accessor<SharedCtx>,
        instance: Instance,
    ) -> dispatch::GuestCallFuture<'a> {
        Box::pin(async move {
            let Self {
                invocation,
                service,
                ready,
                args,
                reply,
            } = *self;
            // Wait for admission before the caller transfers ownership of its arguments.
            if ready.send(()).is_err() {
                return Ok(None);
            }
            let Ok(args) = args.await else {
                return Ok(None);
            };
            let owner = owner(accessor, &invocation.plugin_component_id, &service)?;
            run_companion_call(
                accessor,
                instance,
                &owner.id,
                &owner.endpoint,
                &owner.resources,
                &owner.sequence,
                CompanionCallCommand {
                    flag: None,
                    func_idx: invocation.func_idx,
                    import_name: invocation.import_name,
                    export_name: invocation.export_name,
                    args,
                    result_tys: service.result_tys.clone(),
                    reply,
                    // Recorded by the service's own dispatcher.
                    attributes: None,
                    work: None,
                },
            )
            .await?;
            Ok(None)
        })
    }
}

pub(crate) async fn invoke(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    invocation: &LinkedExportInvocation,
    service: &Arc<ServiceExportCall>,
    captured: &mut CapturedResources,
) -> wasmtime::Result<()> {
    let (ready, accepted) = oneshot::channel();
    let (args_tx, args) = oneshot::channel();
    let (reply, response) = oneshot::channel();
    let job = ResourceCall {
        invocation: invocation.clone(),
        service: service.clone(),
        ready,
        args,
        reply,
    };
    let dispatch = async {
        dispatch::dispatch_to_service(&service.calls, Box::new(job), service.attributes.clone())
            .await
            .map_err(|e| wasmtime::format_err!("service resource callback failed: {e:#}"))
    };
    let transfer = async {
        accepted.await.context("service did not accept callback")?;
        let args = accessor.with(|mut access| {
            captured.extract_params(&mut access.as_context_mut(), params, &service.param_tys)
        })?;
        args_tx
            .send(args)
            .map_err(|_| wasmtime::format_err!("service callback cancelled"))?;
        let mut values = response
            .await
            .context("service stopped before callback reply")??;
        values::prepare_values(accessor, &mut values, &service.result_tys).await?;
        accessor.with(|mut access| inject_results(&mut access.as_context_mut(), values, results))
    };
    tokio::try_join!(dispatch, transfer)?;
    Ok(())
}
