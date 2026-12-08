//! Per-store cancellation signals for the private guest adapters.
use super::link::CONTROLS;
use crate::engine::ctx::SharedCtx;
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;
use wasmtime::component::{Accessor, Linker};

#[derive(Default)]
pub(crate) struct Calls {
    next: u32,
    armed: Option<u32>,
    active: BTreeMap<u32, (CancellationToken, bool)>,
}

pub(crate) fn install(linker: &mut Linker<SharedCtx>) -> wasmtime::Result<()> {
    linker.root().func_wrap(CONTROLS[0], |mut store, (): ()| {
        let calls = &mut store.data_mut().borrow_calls;
        let id = calls.next;
        calls.next = calls.next.wrapping_add(1);
        wasmtime::ensure!(
            !calls.active.contains_key(&id) && calls.armed.is_none(),
            "overlapping callback admission"
        );
        calls.active.insert(id, (CancellationToken::new(), false));
        calls.armed = Some(id);
        Ok((id,))
    })?;
    linker
        .root()
        .func_wrap(CONTROLS[1], |store, (id,): (u32,)| {
            let calls = &store.data().borrow_calls;
            let (cancel, _) = calls
                .active
                .get(&id)
                .ok_or_else(|| wasmtime::format_err!("unknown callback cancellation"))?;
            cancel.cancel();
            Ok(())
        })?;
    linker
        .root()
        .func_wrap(CONTROLS[2], |mut store, (id,): (u32,)| {
            let (_, cancelled) = store
                .data_mut()
                .borrow_calls
                .active
                .remove(&id)
                .ok_or_else(|| wasmtime::format_err!("unknown completed callback"))?;
            Ok((cancelled,))
        })
}

pub(crate) struct Call {
    id: u32,
    signal: CancellationToken,
}
impl Call {
    /// The adapter invokes the raw host function immediately after begin, with
    /// no guest suspension between them. Claim its ticket before the first await.
    pub(crate) fn claim(accessor: &Accessor<SharedCtx>) -> wasmtime::Result<Self> {
        accessor.with(|mut access| {
            let calls = &mut access.data_mut().borrow_calls;
            let id = calls
                .armed
                .take()
                .ok_or_else(|| wasmtime::format_err!("missing guarded callback admission"))?;
            let (signal, _) = calls
                .active
                .get(&id)
                .ok_or_else(|| wasmtime::format_err!("unknown guarded callback"))?;
            let signal = signal.clone();
            Ok(Self { id, signal })
        })
    }
    pub(crate) async fn cancelled(&self, accessor: &Accessor<SharedCtx>) {
        self.signal.cancelled().await;
        accessor.with(|mut access| {
            if let Some(slot) = access.data_mut().borrow_calls.active.get_mut(&self.id) {
                slot.1 = true;
            }
        });
    }
}
