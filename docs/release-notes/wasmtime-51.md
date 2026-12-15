# Wasmtime 51 migration

The runtime moves from Wasmtime 48.0.11 to 51.0.1.
Rebuild components that use the experimental WASI P3 async ABI with compatible tooling;
Wasmtime 49–51 changed cancellation intrinsics and stream/future lifetime validation.
Previously serialized Wasmtime artifacts must be regenerated with the new engine.

## Linked components and services

Wasmtime now rejects recursive entry into one store's concurrent event loop.
A host callback holding an exclusive store borrow cannot recursively drive that store.
Wasmtime 50 permits nested event loops for different stores.

Plain-value linked calls, whether synchronous or asynchronous,
use a per-call store or an explicitly configured warm instance pool.
Because synchronous plain-value linked calls now run in ephemeral stores rather than sharing the caller's store,
a plain-value library does not retain in-memory global state between calls unless it opts into pooling.
A long-running service calling these components does not retain an instance between calls
unless the component has opted into pooling.

Components used through synchronous handle-bearing imports or resource-bearing async imports
run in lazily created companion stores.
A companion group belongs to the root caller's store;
its nested calls share that group through weak references.
Dropping the root store aborts the group's companion tasks and releases their stores.
Guest resource handles remain in their owning companion,
with host proxies forwarding ownership, borrows, and destructor requests across stores.
A resource drop waits for outstanding borrows and is bounded by a destructor timeout.
Startup is serialized per callee; an initializer can invoke another companion
without holding the group directory lock.
All calls to a component selected for companion hosting use that same companion,
including its plain-value methods, so resource state remains consistent.
The group holds weak references to companions.
Only active calls, outstanding resource proxies, pending destructors, and result stream/future pumps
keep a companion alive.
Once these leases end, the companion store is released even if the root service continues running.
Store recipes instantiate only callees that actually require shared-store routing;
other transitive dependencies retain native context metadata without retaining guest instances.
Library start functions therefore run when the callee first instantiates,
rather than merely because a caller imports its interface.
Applications that need startup side effects should call an explicit initialization export.

Synchronous linked calls can lend native WASI 0.2 input and output streams to a companion,
and owned WASI 0.2 streams transfer across the companion boundary.
Borrowed streams return to their original resource table slot when the call finishes or is cancelled,
so existing subscriptions in the caller stay attached.
A synchronous import can forward a stream already carried by the wasmCloud channel,
including unread items from a partially consumed chunk.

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
WebGPU uses wgpu 30 and the wasi-gfx 0.7.0 API.
The workspace pins the upstream WebGPU library change that disables Wasmtime's compilation cache for library consumers.
That removes `option-ext` from the workspace dependency graph.
Switch back to the registry when a release includes the change.
[WebGPU dependency change](https://github.com/wasi-gfx/wasi-gfx-runtime/pull/191)

The admission parser moves with Wasmtime's parser to wasmparser 0.263.0.
Upstream changes also include host allocation fuel accounting,
automatic cooperative yielding, stricter async borrow/reentrance checks,
and a larger set of component-model cancellation fixes.

See the upstream release notes for
[49](https://github.com/bytecodealliance/wasmtime/blob/release-49.0.0/RELEASES.md),
[50](https://github.com/bytecodealliance/wasmtime/blob/release-50.0.0/RELEASES.md), and
[51](https://github.com/bytecodealliance/wasmtime/blob/release-51.0.0/RELEASES.md),
and the [wasi-gfx compatibility PR](https://github.com/wasi-gfx/wasi-gfx-runtime/pull/186).
