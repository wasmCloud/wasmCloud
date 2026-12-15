# NATS JetStream order processor

A component that consumes orders from a JetStream stream, accumulates per-order
totals in a JetStream KV bucket, and publishes a processed-order notification —
using `wasmcloud:nats` rather than `wasmcloud:messaging`.

The point of the example is what `wasmcloud:messaging` cannot express: durable
delivery with explicit acknowledgement, redelivery on failure, compare-and-swap
on a KV revision, and publish deduplication. Those are the reasons the
NATS-native interface exists.

## What it demonstrates

| Behaviour | Where |
| --- | --- |
| At-least-once delivery, and how to actually be idempotent | `accumulate` |
| Auto-ack: returning `Ok` acks, `Err` naks and redelivers | `handle_message` |
| Dropping a poison message instead of retrying it forever | the malformed-body branch |
| CAS on a KV revision, with retry on conflict | `accumulate` |
| Redelivery dedupe by stream sequence | `Total.last_sequence` |
| Publish deduplication via `Nats-Msg-Id` | the notification publish |
| Typed errors instead of string matching | `describe` |

## Prerequisites

A NATS server with JetStream, plus the stream and bucket this component expects.
Neither is created by the component: stream and bucket lifecycle is deliberately
outside `wasmcloud:nats`, so a workload cannot provision storage it was not
granted.

```bash
nats-server -js &

nats stream add ORDERS \
  --subjects 'orders.received' \
  --storage file --retention limits --discard old \
  --max-msgs=-1 --max-bytes=-1 --max-age=24h \
  --dupe-window=2m --replicas 1 --defaults

nats stream add PROCESSED \
  --subjects 'orders.processed' \
  --storage file --dupe-window=5m --replicas 1 --defaults

nats kv add order-totals --history 5
```

The `--dupe-window` on `PROCESSED` is what makes the `Nats-Msg-Id` header do
anything. Without it, a redelivered order publishes a second notification.

## Build

```bash
wash build
```

Every `wasmcloud:nats` function is an `async func`, so this is a **WASI P3**
component: `wash build` compiles it for the `wasm32-wasip2` target, which emits
the component directly. The handler is an `async fn` that awaits its imports
from inside the delivery, and the host keeps delivering to the same instance
while it does.

## Deploy

Where a binding points, as whom, and what it may reach are the *host's* to
declare — a workload asks for a binding and receives what the operator granted
it. `wasmcloud:nats` is configured like every other plugin, as an entry under
`runtime.hostGroups[].plugins`, which renders into the host's config file:

```yaml
host:
  plugins:
    - id: wasmcloud-nats
      allowedHosts: [nats.default.svc:4222]
      allowedIpNameLookups: [nats.default.svc]
      config:
        servers: nats://nats.default.svc:4222
        # Deny-by-default: without these the workload reaches nothing. A
        # subscription's filter subject is checked against this too, so
        # `orders.received` has to be listed even though the grant on the
        # ORDERS stream is what selects the stream.
        subject-allow: orders.processed,orders.received
        stream-allow: ORDERS,PROCESSED
        bucket-allow: order-totals
      # Credentials never appear in a manifest, and never on a command line.
      secretFrom:
        - nats-credentials
```

The entry's `workloadConfig` decides whether a manifest may describe a binding
of its own; it defaults to `deny`, under which the grants above are ceilings a
workload may narrow but never widen.

This component imports `wasmcloud:nats` plainly, so it gets the *unnamed*
binding — the entry's own `config`. A workload that wants two bindings imports
the interface once per label in its WIT world, gives each label its own
`hostInterfaces` entry with `name: <label>`, and the host declares each under
that entry's `bindings.<name>`.

That world cannot keep `include wasmcloud:nats/js-processor@0.1.4;`. An
`include` cannot label what it brings in, and the plain imports it adds would
have no unnamed binding to link against when the workload binds only named
instances. Name the interfaces instead:

```wit
world nats-jetstream-replay {
  import orders: wasmcloud:nats/jetstream@0.1.4;
  import audit: wasmcloud:nats/jetstream@0.1.4;
  import totals: wasmcloud:nats/kv@0.1.4;

  export wasmcloud:nats/jetstream-handler@0.1.4;
}
```

The manifest then says only what it wants delivered:

```yaml
apiVersion: runtime.wasmcloud.dev/v1alpha1
kind: WorkloadDeployment
metadata:
  name: nats-jetstream-replay
spec:
  replicas: 1
  components:
    - name: processor
      image: file://./target/wasm32-wasip2/release/nats_jetstream_replay.wasm
  hostInterfaces:
    - namespace: wasmcloud
      package: nats
      version: "0.1.4"
      interfaces: [types, jetstream, kv, jetstream-handler]
      config:
        # STREAM:filter[:policy[:queue]] — an empty policy slot is the
        # default (`new`), so a queue group needs no policy spelled out
        jetstream-subscriptions: ORDERS:orders.received:all
        ack-mode: auto
        max-in-flight: "32"
```

`subject-allow`, `stream-allow`, `stream-delete-allow`, `bucket-allow`,
`bucket-create-allow`, and `bucket-delete-allow` are the capability boundary.
They are separate on purpose: permission to publish to `orders.processed` does
not carry permission to read or delete the `ORDERS` stream. A `wash host`
accepts a manifest that narrows its declared grants and refuses requests
that widen them or name a binding it does not serve.

`stream-delete-allow` is required in addition to `stream-allow` to purge or
delete stream messages. Purge patterns must be contained in `subject-allow`;
deleting a sequence checks the stored message's subject. All grants default to
deny and a workload may only narrow an operator's declared ceiling.

`bucket-create-allow` and `bucket-delete-allow` gate the `kv-admin` interface's
`create-bucket` and `delete-bucket`, on top of `bucket-allow`.
`bucket-create-allow` lists bucket names, or is `*` for any name, and needs
`bucket-max-bytes` (a size in bytes, or `unlimited`) to cap each bucket. With
`*`, the NATS account must set JetStream stream and storage limits, which then
bound how many buckets there can be.
`bucket-storage-allow` decides whether those buckets may use memory; unset is
file only.

Credentials never appear in `config`. The host merges
`config` → `configFrom` → `secretFrom` (later wins) before the plugin sees them,
so a creds file, JWT + nkey seed, username/password, or token arrives already
resolved. An nkey seed is signed host-side and never crosses into the sandbox.
`nkey-seed-file`, `password-file` and `token-file` take a path on the host in
place of the value. The host rereads those files and `creds` on every reconnect,
so a rotated credential is picked up without redeploying.

### Under `wash dev`

`wash dev` leaves the manifest free to describe its own binding, so a project
stays runnable on its own. Put the same keys (`servers` and the grants)
straight in the interface's `config`, or declare them once for the project as a
`wasmcloud-nats` entry under `dev.plugins` in `.wash/config.yaml`. Its `config`
takes the same keys as the host entry above, but leave out the host entry's
`allowedHosts`, `allowedIpNameLookups` and `secretFrom`:

- Any `allowedHosts` or `allowedIpNameLookups` on a plugin entry installs an
  egress policy for that plugin. A list naming the cluster's NATS service would
  then deny the connection to `127.0.0.1`, which also needs
  `allowedHostLoopbackPorts` and the host-wide loopback gate.
- `secretFrom` must name a source in the project's `secrets:` catalog, so
  copying `nats-credentials` without one fails config resolution. A local
  `nats-server` started as above needs no credentials.

```yaml
dev:
  plugins:
    - id: wasmcloud-nats
      config:
        servers: nats://127.0.0.1:4222
        subject-allow: orders.processed,orders.received
        stream-allow: ORDERS,PROCESSED
        bucket-allow: order-totals
```

`dev.data_nats_url` is the address a binding that names no `servers` of its own
falls back to. The older `dev.wasmcloud_nats` key has been removed, and
`wash dev` refuses a config file that still uses it.

## Try it

```bash
nats pub orders.received "order-1:100"
nats pub orders.received "order-1:50"

nats kv get order-totals order-1     # -> 150@2   (total@last-applied-sequence)
nats sub orders.processed            # -> order-1:100, then order-1:150
```

Replay is what the stream buys you. Deleting the KV bucket and replaying the
stream from sequence 1 rebuilds every total, because the orders are still there:

```bash
nats kv del order-totals --force
nats kv add order-totals --history 5
nats consumer add ORDERS replay --deliver all --ack explicit --defaults
```

A malformed body is acked and dropped rather than redelivered forever. Under
`ack-mode: auto` the host owns the acknowledgement, so returning `Err` would nak
and retry something that can never succeed; `term()` needs `ack-mode: manual`.

```bash
nats pub orders.received "not-an-order"
# -> "dropping malformed order at sequence N" in the host log, then acked
```

## Notes

- `component: <id>` scopes an entry's subscriptions to one component of the
  workload. Without it, every component that exports the matching handler
  attaches — so a multi-component workload is refused at deploy rather than
  started with each message handled twice.
- `ack-mode: auto` means the host acks on `Ok` and naks on `Err` or trap. Set
  `manual` to take over, and call `handle.ack()` / `nak()` / `term()` yourself.
- `max-in-flight` bounds concurrent handler invocations per consumer. Without a
  bound, a backlog spike fans out into the component pool all at once.
- `max-ack-pending` is what the host asks the *server* for, and it is the only
  bound in the chain the server enforces: past that many unsettled deliveries
  JetStream stops sending. Unset, it is `max-in-flight` doubled, capped at
  `subscription-capacity` — enough that a handler always has the next message
  waiting, never so much that the buffer they wait in overflows. Set `0` to
  defer to the server's own default. A queue group shares one durable, so the
  value is the budget for the whole group and replicas divide it.
- `subscription-capacity` bounds a subscription's backlog in *messages* and
  `subscription-capacity-bytes` (32 MiB by default) bounds the same backlog in
  bytes. Large payloads exhaust the second long before the first. Core NATS has
  no flow control, so a core subscription whose publisher outruns it sheds at
  whichever bound it reaches — the host logs the running count and the subject.
  A fan-out that must not lose messages belongs on JetStream, where
  `max-ack-pending` makes the server wait instead.
- The component is per-request. It holds no consumer and no stream, so it scales
  down to nothing between bursts — the host owns the subscription.
