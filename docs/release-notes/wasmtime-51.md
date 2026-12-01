# Wasmtime 51 migration

The runtime moves from Wasmtime 48.0.10 to 51.0.0.
Rebuild components that use the experimental WASI P3 async ABI with compatible tooling;
Wasmtime 49–51 changed cancellation intrinsics and stream/future lifetime validation.
Previously serialized Wasmtime artifacts must be regenerated with the new engine.

## Linked components and services

Wasmtime now rejects recursive entry into one store's concurrent event loop.
A synchronous WIT import still uses an async host callback,
but that callback cannot call a linked guest by recursively driving the same store.
Wasmtime 50 permits nested event loops for different stores.

Plain-value linked calls, whether synchronous or asynchronous,
use a per-call store or an explicitly configured warm instance pool.
A long-running service calling these components does not retain an instance between calls
unless the component has opted into pooling.

Components used through synchronous handle-bearing imports instead run in lazily created companion stores.
A companion group belongs to the root caller's store;
its nested calls share that group through weak references.
Dropping the root store aborts the group's companion tasks and releases their stores.
Guest resource handles remain in their owning companion,
with host proxies forwarding ownership, borrows, and destructor requests across stores.
A resource drop waits for outstanding borrows.
All calls to a component selected for companion hosting use that same companion,
including its plain-value methods, so resource state remains consistent.
Such a component can therefore remain resident for the lifetime of a long-running root service.

Streams and futures use the existing channel pumps when crossing a companion boundary.
Scalar and string payloads are supported directly;
structured payloads require the existing `Engine::stream_payloads()` registration.
The pumps preserve incremental delivery and backpressure.
Wasmtime's public API still cannot reconstruct an `error-context` in another store:
cross-store signatures should carry a plain error payload such as `result<_, string>`.
An async call confined to a shared store continues to use its native store-bound handles.

## HTTP, sockets, and async execution

- WASI P2 zero-length TCP writes succeed during an active write.
  Empty loopback writes consume no queue entries or memory budget.
- Accepted TCP sockets retain the peer address reported by `accept`,
  so remote-address lookup survives a peer reset.
- Custom stream producers and consumers propagate the newly fallible `remaining()` calls.
- Resource aliases in P3 bindings use their host implementation types.
  UDP incoming-stream and DNS resolver destruction follow the new async signatures.
- HTTP remains on the runtime's custom policy, routing, and connection layers.
  Upstream WASI HTTP fixes include stricter body/header validation and cancellation cleanup.
- Wasmtime 51 defaults to 64 active fibers per store.
  Warm instances with higher configured concurrency receive extra fiber capacity;
  services receive capacity for their existing invocation ceiling and co-drivers.
  Other stores retain Wasmtime's bounded default.
- Host component plugins attribute callers and cancellation through `TaskGroupId`
  and a task-group hook, replacing guest-task stack inspection.
  Concurrent accessor tasks now use async closures.

## Embedding and dependency changes

This is a Rust API breaking change.
`wash_runtime::wasmtime` reexports Wasmtime 51.
Embedding code that tracks concurrent invocations now obtains a `TaskGroupId`
through the active call's `group()` method.
Continue constructing store contexts with `SharedCtx::new`,
which initializes the private companion ownership state.
The public WebGPU `gpu` field now uses wgpu 30 through wasi-gfx 0.7.0;
use the reexported dependency types consistently.

The wasi-gfx Wasmtime compatibility change has been merged and published as 0.7.0.
The runtime uses registry packages and requires no Git patches.
The admission parser moves with Wasmtime's parser to wasmparser 0.263.0.
Upstream changes also include host allocation fuel accounting,
automatic cooperative yielding, stricter async borrow/reentrance checks,
and a larger set of component-model cancellation fixes.

Potential future tuning includes releasing idle pooling-allocator memory
and configuring Wasmtime's new WASI buffer-size options.
The upgrade preserves the current runtime policy for both.

See the upstream release notes for
[49](https://github.com/bytecodealliance/wasmtime/blob/release-49.0.0/RELEASES.md),
[50](https://github.com/bytecodealliance/wasmtime/blob/release-50.0.0/RELEASES.md), and
[51](https://github.com/bytecodealliance/wasmtime/blob/release-51.0.0/RELEASES.md),
and the [wasi-gfx compatibility PR](https://github.com/wasi-gfx/wasi-gfx-runtime/pull/186).
