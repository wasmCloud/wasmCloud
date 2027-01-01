//! Drain a guest's `stream<u8>` into memory, bounded.
//!
//! Several async host impls take a `stream<u8>` from a guest but hand a
//! *complete* byte payload to their backend — a message body going to core
//! NATS, an object body going to a blobstore `write_data`. Each one has to pipe
//! the reader into a consumer, wait for the stream to end, and turn the result
//! into its own WIT error type. That mechanism is identical everywhere and
//! lives here; only the limit and the error mapping differ per caller.
//!
//! A backend that can forward a stream incrementally should not use this — it
//! exists for the ones that cannot.
//!
//! A per-call `limit` bounds one body, not the sum: a guest that starts many
//! collections at once holds up to `limit` bytes in each. A caller that needs
//! the sum bounded passes a shared [`CollectBudget`] to
//! [`collect_stream_charged`], which charges every byte as it arrives. A
//! budget can have a parent ([`CollectBudget::with_parent`]), so one tenant's
//! share and the host's total are enforced by the same charge.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use wasmtime::component::{Accessor, HasData, Source, StreamConsumer, StreamReader, StreamResult};

/// Why a collection did not produce a complete body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CollectError {
    /// The stream tried to deliver more than the caller's limit. Reported
    /// without buffering the excess, so an unbounded guest cannot balloon host
    /// memory before the backend's own size limit gets a chance to reject it.
    LimitExceeded { limit: usize },
    /// Taking the next chunk would push the bytes held by every collection
    /// charged to the same [`CollectBudget`], or to one of its parents, past
    /// that budget's ceiling, which `ceiling` names. Reported without buffering
    /// the chunk, like [`CollectError::LimitExceeded`].
    BudgetExhausted { ceiling: usize },
    /// The collector went away without reporting. Unreachable while `Drop` is
    /// the reporting path, and surfaced rather than silently read as an empty
    /// body if that ever stops being true.
    Abandoned,
}

impl std::fmt::Display for CollectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CollectError::LimitExceeded { limit } => {
                write!(
                    f,
                    "stream exceeded the host collection limit of {limit} bytes"
                )
            }
            CollectError::BudgetExhausted { ceiling } => {
                write!(
                    f,
                    "in-progress stream collections already hold close to \
                     their shared limit of {ceiling} bytes"
                )
            }
            CollectError::Abandoned => {
                f.write_str("stream collector was dropped without reporting")
            }
        }
    }
}

/// A ceiling on the bytes held by every collection charged to it, together.
///
/// Charged per chunk as it is collected, not reserved up front: a collection
/// holding 1 KiB costs 1 KiB of the budget, not its whole per-call `limit`. A
/// collection that would cross the ceiling fails rather than waits. Waiting
/// could deadlock, since every partly filled collection holds budget that is
/// only returned when it finishes, and none could finish.
///
/// The count is of bytes received, not the capacity the buffers allocated, so
/// it bounds what a guest delivers and is not an exact reading of the heap.
///
/// A budget with a parent charges every byte to both, and refuses it if either
/// is full. A tenant's share is a child of the host's total, so a tenant can
/// fill its own share without starving the others.
#[derive(Debug)]
pub(crate) struct CollectBudget {
    held: AtomicUsize,
    ceiling: usize,
    parent: Option<Arc<CollectBudget>>,
}

impl CollectBudget {
    #[cfg(any(
        test,
        all(
            feature = "wasi-blobstore",
            feature = "wasm_component_model_implements"
        )
    ))]
    pub(crate) fn new(ceiling: usize) -> Arc<Self> {
        Arc::new(Self {
            held: AtomicUsize::new(0),
            ceiling,
            parent: None,
        })
    }

    /// A budget of `ceiling` bytes whose every charge also counts against
    /// `parent`.
    #[cfg(any(
        test,
        all(
            feature = "wasi-blobstore",
            feature = "wasm_component_model_implements"
        )
    ))]
    pub(crate) fn with_parent(ceiling: usize, parent: Arc<CollectBudget>) -> Arc<Self> {
        Arc::new(Self {
            held: AtomicUsize::new(0),
            ceiling,
            parent: Some(parent),
        })
    }

    #[cfg(all(
        feature = "wasi-blobstore",
        feature = "wasm_component_model_implements"
    ))]
    pub(crate) fn ceiling(&self) -> usize {
        self.ceiling
    }

    /// Bytes currently held by charges against this budget.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }

    /// Charge `bytes` against the budget, or `None` if they do not fit.
    #[cfg(test)]
    pub(crate) fn charge(self: &Arc<Self>, bytes: usize) -> Option<BudgetCharge> {
        let mut charge = BudgetCharge {
            budget: Arc::clone(self),
            bytes: 0,
        };
        charge.grow(bytes).is_ok().then_some(charge)
    }

    /// Take `bytes` from this budget and every parent, or none of them.
    /// On refusal, the ceiling of the budget that refused.
    fn try_take(&self, bytes: usize) -> Result<(), usize> {
        self.try_take_here(bytes)?;
        if let Some(parent) = &self.parent
            && let Err(ceiling) = parent.try_take(bytes)
        {
            self.held.fetch_sub(bytes, Ordering::AcqRel);
            return Err(ceiling);
        }
        Ok(())
    }

    fn try_take_here(&self, bytes: usize) -> Result<(), usize> {
        let mut held = self.held.load(Ordering::Acquire);
        loop {
            let Some(next) = held.checked_add(bytes).filter(|&next| next <= self.ceiling) else {
                return Err(self.ceiling);
            };
            match self
                .held
                .compare_exchange_weak(held, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Ok(()),
                Err(current) => held = current,
            }
        }
    }

    /// Return `bytes` to this budget and every parent.
    fn release(&self, bytes: usize) {
        self.held.fetch_sub(bytes, Ordering::AcqRel);
        if let Some(parent) = &self.parent {
            parent.release(bytes);
        }
    }
}

/// Bytes charged against a [`CollectBudget`], returned to it on drop.
///
/// [`collect_stream_charged`] hands one back with the collected body so the
/// caller can keep the bytes counted for as long as it holds them.
#[derive(Debug)]
pub(crate) struct BudgetCharge {
    budget: Arc<CollectBudget>,
    bytes: usize,
}

impl BudgetCharge {
    /// Add `bytes` to this charge if the budget and its parents have room for
    /// them. On refusal, the ceiling of the budget that refused.
    fn grow(&mut self, bytes: usize) -> Result<(), usize> {
        self.budget.try_take(bytes)?;
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for BudgetCharge {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// Collect every byte `stream` delivers, up to `limit`.
///
/// Pass [`usize::MAX`] for an unbounded collection.
///
/// A stream the guest abandons part-way is indistinguishable from one it ended
/// deliberately: both yield whatever bytes arrived. There is no separate
/// end-of-stream signal to check, so a caller cannot tell a truncated body from
/// a complete one.
pub(crate) async fn collect_stream<T, D>(
    accessor: &Accessor<T, D>,
    stream: StreamReader<u8>,
    limit: usize,
) -> wasmtime::Result<Result<Vec<u8>, CollectError>>
where
    T: 'static,
    D: HasData,
{
    Ok(collect(accessor, stream, limit, None)
        .await?
        .map(|(bytes, _)| bytes))
}

/// [`collect_stream`], charging every byte against `budget` as it arrives.
///
/// The returned [`BudgetCharge`] covers the whole body; the bytes stay counted
/// until the caller drops it. A collection that fails returns its charge
/// before it reports.
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasm_component_model_implements"
))]
pub(crate) async fn collect_stream_charged<T, D>(
    accessor: &Accessor<T, D>,
    stream: StreamReader<u8>,
    limit: usize,
    budget: &Arc<CollectBudget>,
) -> wasmtime::Result<Result<(Vec<u8>, BudgetCharge), CollectError>>
where
    T: 'static,
    D: HasData,
{
    let charge = BudgetCharge {
        budget: Arc::clone(budget),
        bytes: 0,
    };
    Ok(collect(accessor, stream, limit, Some(charge))
        .await?
        .and_then(|(bytes, charge)| match charge {
            Some(charge) => Ok((bytes, charge)),
            // The consumer hands back the charge it was built with; a
            // collection that lost it is reported like one that went away.
            None => Err(CollectError::Abandoned),
        }))
}

type Collected = Result<(Vec<u8>, Option<BudgetCharge>), CollectError>;

async fn collect<T, D>(
    accessor: &Accessor<T, D>,
    stream: StreamReader<u8>,
    limit: usize,
    charge: Option<BudgetCharge>,
) -> wasmtime::Result<Collected>
where
    T: 'static,
    D: HasData,
{
    let (tx, rx) = tokio::sync::oneshot::channel::<Collected>();
    accessor.with(|mut a| {
        stream.pipe(
            &mut a,
            CollectConsumer {
                buf: Vec::new(),
                limit,
                charge,
                done: Some(tx),
            },
        )
    })?;
    Ok(rx.await.unwrap_or(Err(CollectError::Abandoned)))
}

/// A [`StreamConsumer`] that accumulates every byte written and hands the
/// buffer back once the stream ends. The runtime drops the consumer at
/// end-of-stream, which fires [`Drop`] and delivers the bytes over `done`.
struct CollectConsumer {
    buf: Vec<u8>,
    limit: usize,
    /// Every byte in `buf`, charged to a shared budget. `None` for an
    /// uncharged collection, and for a refused one, whose charge is dropped
    /// (returning its bytes to the budget) before the refusal is reported.
    charge: Option<BudgetCharge>,
    done: Option<tokio::sync::oneshot::Sender<Collected>>,
}

impl Drop for CollectConsumer {
    fn drop(&mut self) {
        if let Some(tx) = self.done.take() {
            let _ = tx.send(Ok((std::mem::take(&mut self.buf), self.charge.take())));
        }
    }
}

impl<D> StreamConsumer<D> for CollectConsumer {
    type Item = u8;

    fn poll_consume(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        store: wasmtime::StoreContextMut<D>,
        src: Source<Self::Item>,
        finish: bool,
    ) -> std::task::Poll<wasmtime::Result<StreamResult>> {
        let this = self.get_mut();
        let mut src = src.as_direct(store);
        let bytes = src.remaining()?;
        if bytes.is_empty() {
            // No items offered (count == 0). This is an unbounded in-memory
            // sink, so it is always ready to accept; the actual end-of-stream
            // is observed via `Drop`.
            return std::task::Poll::Ready(Ok(if finish {
                StreamResult::Cancelled
            } else {
                StreamResult::Completed
            }));
        }
        let n = bytes.len();
        if this.buf.len().saturating_add(n) > this.limit {
            // Refuse the excess instead of buffering it; delivering the error
            // here (rather than via `Drop`) is what lets the caller see the
            // limit failure instead of a truncated body.
            //
            // `Dropped` — not `Cancelled` — is the disposition for refusing
            // items: it means "this consumer will accept no more", which is
            // exactly the case, and it is what wasmtime documents for an error
            // reported by other means (here, `done`). `Cancelled` is reserved
            // for wrapping up early under `finish`, and returning it without
            // taking an item while `finish` is false traps the caller.
            //
            // Return any budget charge before reporting, so a caller that
            // retries on the error finds the bytes already released.
            drop(this.charge.take());
            if let Some(tx) = this.done.take() {
                let _ = tx.send(Err(CollectError::LimitExceeded { limit: this.limit }));
            }
            return std::task::Poll::Ready(Ok(StreamResult::Dropped));
        }
        if let Some(charge) = this.charge.as_mut()
            && let Err(ceiling) = charge.grow(n)
        {
            // Refused the same way as the per-call limit above, for the same
            // reason: the chunk is never buffered. The charge is returned
            // before the error is sent, as above.
            drop(this.charge.take());
            if let Some(tx) = this.done.take() {
                let _ = tx.send(Err(CollectError::BudgetExhausted { ceiling }));
            }
            return std::task::Poll::Ready(Ok(StreamResult::Dropped));
        }
        this.buf.extend_from_slice(bytes);
        src.mark_read(n);
        std::task::Poll::Ready(Ok(StreamResult::Completed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_charge_fits_up_to_the_ceiling_and_returns_on_drop() {
        let budget = CollectBudget::new(10);
        let first = budget.charge(6).expect("6 of 10 fits");
        assert!(budget.charge(5).is_none(), "6 + 5 is past 10");
        let second = budget.charge(4).expect("6 + 4 is exactly 10");
        assert_eq!(budget.held(), 10);
        drop(first);
        assert_eq!(budget.held(), 4);
        drop(second);
        assert_eq!(budget.held(), 0);
    }

    #[test]
    fn a_refused_growth_leaves_the_charge_as_it_was() {
        let budget = CollectBudget::new(8);
        let mut charge = budget.charge(5).unwrap();
        assert_eq!(charge.grow(4), Err(8));
        assert_eq!(budget.held(), 5);
        assert_eq!(charge.grow(3), Ok(()));
        assert_eq!(budget.held(), 8);
        drop(charge);
        assert_eq!(budget.held(), 0);
    }

    #[test]
    fn a_charge_near_usize_max_does_not_overflow() {
        let budget = CollectBudget::new(usize::MAX);
        let _big = budget.charge(usize::MAX - 1).unwrap();
        assert!(budget.charge(2).is_none());
    }

    #[test]
    fn a_child_charge_counts_against_its_parent_too() {
        let host = CollectBudget::new(10);
        let tenant = CollectBudget::with_parent(6, Arc::clone(&host));
        let charge = tenant.charge(4).unwrap();
        assert_eq!((tenant.held(), host.held()), (4, 4));
        drop(charge);
        assert_eq!((tenant.held(), host.held()), (0, 0));
    }

    #[test]
    fn a_full_child_refuses_while_its_parent_has_room() {
        let host = CollectBudget::new(10);
        let tenant = CollectBudget::with_parent(6, Arc::clone(&host));
        let mut charge = tenant.charge(6).unwrap();
        assert_eq!(charge.grow(1), Err(6), "the tenant's share refuses");
        assert_eq!((tenant.held(), host.held()), (6, 6));
        drop(charge);
    }

    #[test]
    fn a_full_parent_refuses_and_the_child_keeps_nothing() {
        let host = CollectBudget::new(10);
        let a = CollectBudget::with_parent(8, Arc::clone(&host));
        let b = CollectBudget::with_parent(8, Arc::clone(&host));
        let _a_holds = a.charge(8).unwrap();
        let mut b_charge = b.charge(0).unwrap();
        assert_eq!(b_charge.grow(3), Err(10), "the host's total refuses");
        assert_eq!(b.held(), 0, "the refused bytes left the child as well");
        assert_eq!(b_charge.grow(2), Ok(()));
        assert_eq!(host.held(), 10);
    }
}
