# wasmCloud Threat Model

This document covers this repository, laying out what wasmCloud defends against, its trust model, and what we treat as a security vulnerability.

To report a vulnerability, follow [SECURITY.md](SECURITY.md).

## Scope

In scope:

- The host: `wash host` and the `wash-runtime` crate, including the plugins it ships.
- `runtime-operator`, `runtime-gateway`, and the Helm charts in `charts/`.
- Release builds with default features, on the platforms we publish.

Out of scope:

- `wash dev` and other developer-focused workflows which run developer-controlled code on the developer's own machine.
- Features marked experimental, and non-default build features.
- End-user applications deployed onto wasmCloud.

## Actors and trust

| Actor | Trust | Why |
| --- | --- | --- |
| Operator | Trusted | Runs the cluster and the hosts, and sets host flags and chart values. Anything an operator can configure is not an attack. |
| Control plane | Trusted | `runtime-operator`, and anyone who can publish on the host's `runtime.host.>` NATS subjects. Either can start workloads with grants; embedders can require independently signed identity leases as described below. |
| Workload spec author | Trusted to grant | A workload's spec (allowed hosts, volumes, config, secrets, interfaces) is a set of grants. The host cannot tell who wrote it. Host flags bound what any spec can grant. |
| Plugin author | Trusted | A native plugin is host code. A Wasm host component plugin is sandboxed, but it serves every workload that binds it. |
| Component code | **Untrusted** | The primary adversary. We assume it is hostile from its first instruction. |
| Network peers | **Untrusted** | Inbound HTTP clients, egress responses, and message payloads. |
| OCI artifacts | **Untrusted content** | Components are sandboxed. Their provenance (who published them) is the operator's concern; the host does not verify signatures. |

If your platform lets tenants write workload specs, the spec author is untrusted too. The runtime does not decide who may author a spec, so constrain specs before they reach a host, with Kubernetes RBAC and admission policy.

## Trust boundaries

```
 operator / control plane (trusted)
        │  workload specs, host flags
        ▼
 ┌──────────── host process (trusted) ─────────────────────────┐
 │  wasmtime + wash-runtime + native plugins                   │
 │                                                             │
 │   ┌─ workload A ─┐  ✗  ┌─ workload B ─┐   ┌─ Wasm plugin ─┐ │
 │   │ untrusted    │     │ untrusted    │──▶│ serves both   │ │
 │   └──────────────┘     └──────────────┘   └───────────────┘ │
 └───────┬────────────────────────────────────────┬────────────┘
         │ ingress (via runtime-gateway)          │ egress
     untrusted clients                       network / cluster
```

### 1. Component ↔ host

The wasmtime sandbox, plus the interfaces the host links into it. A component holds no ambient authority; it has only the imports its spec grants.

- **Malformed binaries.** A component arrives as untrusted bytes. The host validates, compiles and instantiates it, and may refuse it, but no binary may crash the host or corrupt its memory.
- **Resource use.** A component consumes CPU, memory, connections, file descriptors, instance slots and scratch disk. Memory, connections and file descriptors have per-workload and host-wide limits; CPU, instance slots and scratch size do not yet (see [Known limitations](#known-limitations)).

### 2. Workload ↔ workload

Each workload has its own stores, memory and virtual network: `127.0.0.1` inside a workload reaches only that workload. Workloads interact only through interfaces the host links between them.

### 3. Workload ↔ plugin

The host asserts the caller's workload identity to the plugin, and a guest cannot set or forge it. A plugin must authorize on that identity, never on an identity passed in a call's arguments.

### 4. Workload ↔ network (through the host)

Egress a workload originates is limited by its `allowedHosts` and by the host's address policy. Ingress reaches only the workloads that declared a route. Native plugins are host code: their own connections follow their configuration, not any workload's grants.

Every peer is untrusted, in both directions. The host parses HTTP, TLS, NATS and OCI registry traffic from peers, and no malformed request or response may crash it or corrupt its memory. Request, response and message bodies pass to the component unparsed; how it handles their content (XML, JSON or anything else) is its own concern, confined to its sandbox.

### Authenticated workload identity leases

Rust embedders that install `WorkloadCredentials` can configure a `LeaseVerifier`.
With a verifier, the host requires signed leases by default and authenticates each start and renewal before storing its identity grant or lease.
The built-in verifier checks a compact Ed25519 JWS using locally configured public keys.
Its claims bind the host ID, workload ID, namespace, `identity_ref`, the owner's kind/name/UID, and approved component digests,
with bounded issue and expiry times and a strictly increasing renewal sequence.
A lease can explicitly allow any digest instead. It then authenticates the workload but not its code:
whoever can publish that workload's start chooses the components that run as its identity.
The host still hashes what it loads and reports those digests to the issuer.
A refused renewal changes neither the issuer token, sequence, lease expiry nor identity presentation.
Publishing to the host's control subjects alone cannot assign an identity to a workload the operator did not approve, extend its authenticated lease, or poison the issuer token.
The authenticated JWS itself is presented to the issuer, which still decides whether to issue an SVID.
Released workload IDs retain their highest accepted sequence for one hour plus 60 seconds after release, so a stopped workload's accepted lease cannot be replayed as a new start.
This replay-protection state is in memory and is lost when the credentials store is recreated or the host restarts.

This lease authenticates identity assignment only, not the complete workload specification.
Config, secret grants, `allowedHosts`, volumes, and the grant's presentation scope (JWT audiences, ingress hosts, mTLS destinations and peer trust domains) remain unsigned control-plane grants.
Changing those fields does not invalidate the lease.
A publisher that holds a valid lease the host has not yet consumed, for example one taken from a refused start, one sent before the operator's own start, or one replayed after a host restart, can start the approved workload with a wider scope.
It could accept callers from every federated trust domain, claim ingress host names, add JWT audiences, or add mTLS destinations that secrets may then be sent over.
Under this document's trust model control-plane publishers are trusted, so this is not a vulnerability; restrict control-plane publishers and constrain workload specifications separately.
In the operator integration, workloads without an `identityRef` carry no identity lease and their starts retain the existing trust in control-plane NATS publishers.
Native embedders likewise authenticate only starts that use the identity-grant API; ordinary starts carry no such proof.

Identity presentation and credentials derived through OAuth token exchange or AWS STS stop serving when the last authenticated lease expires, even without a stop or revocation.
This is local enforcement; it does not revoke tokens already presented to external services.
The operator can sign leases from fixed namespace-scoped identity policies and a locally held key.
It persists sequences before dispatch so restarts and leader changes cannot roll a renewal back.

This is defense in depth for embedders; the shipped `wash` binary does not install workload credentials.
Without a verifier, legacy leases retain the existing trust in the control plane.
For one release, `with_legacy_leases(true)` permits unsigned leases with a verifier for migration.
Those unsigned starts do not have the authenticated-lease guarantee, and a signed workload cannot downgrade through renewal.
NATS credentials still authorize scheduling, stopping and other control-plane actions.
Keep them protected, configure verification before accepting identity-bearing starts, and preload overlapping public keys before signing-key rotation.

## Security goals

This section details goals that are expected to hold for a host with default settings.

A breach of one is a vulnerability unless mentioned in [Known limitations](#known-limitations).

1. **Sandbox.** A component runs only as WebAssembly in its own instance. Whatever bytes it contains, it cannot execute native code, read or write memory outside its own linear memories and tables, call a host function it was not linked to, or crash or corrupt the host.
2. **Grants.** A component reaches only the hosts, addresses, files, config, secrets and interfaces its spec grants.
3. **Isolation.** A workload cannot read or modify another workload's memory, files, connections or state unless they are explicitly shared, and reaches another workload's services only through interfaces linked between them.
4. **Host.** A workload cannot reach the host's own credentials, configuration, kernel filesystems or listeners. It reaches the machine's loopback only when the operator and its spec both allow it, and never a port the host owns that way.
5. **Egress.** Raw socket and `wasi:http` egress reach only the addresses that the spec and the host's address policy permit, which by default excludes loopback, link-local (including cloud metadata) and multicast.
   An exact HTTP or HTTPS loopback URL in `allowedHosts` grants only that host, scheme, and effective port through `wasi:http`, with the operator's loopback enablement.
   Wildcards and arbitrary names resolving to loopback do not grant that exception; host-owned ports stay refused and grants are checked before pooled reuse.
   It grants no raw socket access to the host.
   HTTP and gRPC can reach `host.wasmcloud.internal` only with the host's loopback enablement and the calling component's explicit TCP port grant in `allowedHostLoopbackPorts`,
   checked on every request even when components in a workload share a connection pool.
   HTTP and gRPC must also satisfy `allowedHosts`, including scheme and port restrictions; the TCP port grant never overrides that policy.
   Custom HTTP handlers receive only the exact authorized scheme, host, and effective port.
   This route resolves locally to host loopback, preserves the hostname for HTTP and TLS, and refuses host-owned ports.
6. **Resources.** One workload cannot exhaust the host's memory, connections or file descriptors beyond the limits the operator set.
7. **Untrusted input.** No request, response, message or registry artifact from a peer can crash the host or corrupt its memory.
8. **Reuse.** Component calls get fresh stores by default. A store stays warm only when the component and every component linked into it opt in. Reused memory, scratch volumes and cached artifacts must not expose data beyond a workload's grants.

## Operator settings that weaken a goal

Some settings accept `count`, which eases migration but weakens the security model. The `count` setting, where applicable, reports what policy would have refused, but allows the operation.

Private address ranges (RFC 1918, ULA, CGNAT) are reachable unless the operator sets `--deny-private-ranges`, since reaching a sibling service on a private address is the ordinary in-cluster case.

| Setting | Goal | Effect |
| --- | --- | --- |
| `--socket-egress=count` | 5 | Raw socket and HTTP address restrictions are counted, not enforced. |
| `--guest-memory-mode=count` | 6 | Total guest memory is counted, not enforced. |
| `--guest-memory-mode=growth` | 6 | Up to 2 MiB of each memory's first allocation (an instance's initial memory) is not charged to the budget. `--max-process-memory` refuses new instances and growth once the host is over its limit, but cannot stop admitted instances writing the initial memory they hold. The host is overcommitted by however much of it they come to touch, up to `--max-initial-guest-memory`: four times `--max-guest-memory` unless set, so by default about three times a container limit the budget was derived from. |
| `--memory-reservation` below 4 GiB, `--memory-guard-size` below 32 MiB | 6 | Reduces hardware defense in depth. The default 4 GiB reservation covers a 32-bit dynamic index, and the 32 MiB guard covers many constant offsets; larger offsets still need bounds checks at the defaults. Smaller layouts rely more on software bounds checks for isolation, whose bugs could expose a sibling's memory. More explicit checks can slow guest memory access. |
| `--deny-special-ranges=false` | 5 | Loopback, link-local and metadata addresses become reachable. |
| `--http-local-routing` | 3 | Any workload can claim a hostname and receive its neighbors' requests, in plaintext. |
| `--wasi-webgpu` | 1 | The GPU and its driver sit outside wasmtime's isolation. |
| `--wasi-tls` | 5 | Guest `wasi:tls` connections trust the public webpki roots, not `--http-client-ca-path`, `--http-client-trust-roots` or a host group's `trustBundles`, unless a plugin `tls` grant supplies a provider. The addresses they reach stay under the socket policy. |
| `--allow-insecure-registries` | — | Pulls use plain HTTP, so registry credentials travel unencrypted. |

The following are enforced in every mode:

- `wasi:http` requests to a host outside `allowedHosts`.
- The machine's own loopback, which needs `--allow-host-loopback` *and* a grant in the workload's spec, and never reaches a port the host owns.
- Listening: a component cannot accept connections. A service listens on its workload's virtual network, and outside it only on ports its spec publishes, which needs `--publish-ports` *and* a `publish` entry in the spec.
- Published ports are first come, first served on a host, whatever the namespace. On hosts shared between tenants, one tenant can publish a port first and keep another from placing, or receive connections clients meant for the other. The operator's `publishedPortRanges` therefore grants each namespace its own ports, and a namespace it does not list may publish none, so by default no Workload can publish. A clash with another namespace's Workload is reported without naming it.
- `hostPath` volumes: one must lie inside an `--allowed-host-path` directory, and none may expose a reserved host path, a kernel filesystem, or the `emptyDir` scratch holding other workloads' volumes.
- Per-workload and host-wide connection limits.

## What we treat as a vulnerability

A breach of a security goal is a vulnerability unless it is listed in [Known limitations](#known-limitations).

For example:

- A component, request, response or registry artifact that crashes the host, hangs it, or corrupts its memory.
- A component reaching something its spec does not grant, or bypassing a control that is enforced in every mode.
- Any cross-workload effect beyond contention for shared resources within their configured limits: reading, writing, impersonating, or reaching another workload.
- Forging the workload identity that the host asserts to a plugin.
- A component or an unauthenticated peer making the host use resources far out of proportion to the request.
- A secret reaching a workload it is not bound to, a log, or a metric.
- Component instance state surviving a call without opting into warm reuse.

## What we do not treat as a vulnerability

- **Attacks that need a trusted actor.** This includes an operator flag, NATS credentials for the control plane, a native plugin, or a spec that grants the access in question.
- **Documented relaxations.** A count mode, or reachable private ranges, allowing what this document says it allows is by design. Bypassing an enforcing setting is a vulnerability.
- **Warm instance state.** Opt-in warm instances retain guest state and their initial configuration, including secrets supplied through it, until retirement. `max_invocations` bounds their call count; `0` means no limit.
- **Bugs confined to the sandbox.** A component that traps, misbehaves or computes the wrong answer harms only itself.
- **Resource use within limits.** A component may use everything it is entitled to, including the time it takes to compile a component the spec chose to run. A binary that crashes the compiler is a vulnerability; one that is merely slow to compile is not.
- **Side channels.** Spectre-class and timing side channels between workloads sharing a host. See [Known limitations](#known-limitations).
- **Defense-in-depth gaps.** Missing hardening that no attack demonstrates. We welcome these as ordinary issues.
- **Upstream bugs.** These belong to wasmtime and other dependencies. Report them upstream; tell us too if wasmCloud needs a release to pick up the fix.

## Known limitations

- **The `hostPath` allowlist is host-wide.** Every workload on a host may mount any directory the operator allowed. It is a guardrail, not a multi-tenant storage policy; where tenants author workloads, refuse their raw `hostPath` volumes before they reach a host.
- **Scratch volumes are not size-limited.** Each `emptyDir` is removed when its workload stops, but nothing caps its size. Put `--scratch-root` on a volume with a size limit.
- **A socket grant by name trusts that name's DNS.** An `allowedHosts` name entry permits the addresses the workload's own lookup returned, so whoever controls the name decides where it points, within the address policy.
- **One isolation layer.** Workloads on one host are separated by wasmtime alone. For mutually hostile tenants, give each its own host group or node.
- **CPU is not shared fairly.** The host reclaims calls that their callers have abandoned, but it does not cap a workload's share of CPU. Pod CPU limits bound the host as a whole.
- **Instance slots are host-wide.** The pooling allocator's instance limit is shared by every workload on a host, not partitioned between them.
- **Native plugins resolve their own names.** For a native plugin, the host checks the endpoint the plugin declares, but cannot filter the addresses a hostname resolves to. Prefer IP or CIDR entries in a native plugin's `allowedHosts`.
- **Wasm host component plugins are shared.** A bug in one is a cross-tenant bug. A plugin that fails restarts, but calls in flight at the time are lost.
- **Guest output reaches host logs.** Treat log content written by a guest as untrusted.
- **Workload IDs come from the control plane.** The host relies on each being unique. Reusing an ID would let a new workload inherit the old one's pooled connections, and code still running from the old run can reach the new run's plugin connections.
- **Identity leases require a configured verifier.** Embedders that install workload credentials without a verifier trust control-plane identity grants and lease expiry. Configure signed identity leases as described above to authenticate those assignments. Restrict who may publish to `runtime.host.>`.
- **Injected credentials can be echoed back.** The host scrubs a substituted or brokered credential from response headers and error bodies, but not from successful response bodies. A granted destination that echoes requests hands the credential to the workload. Grant credentials only to the routes that need them.
- **Egress response scrubbing leaks timing.** The scrubber holds back a chunk tail that could begin the secret until the next chunk arrives, so release timing depends on how much of the tail matches. Exploiting this needs a cooperating destination and a quiet network; the secret's content never leaks.
- **Broker signing keys sign what they are given.** A signer signs the bytes a component sends, framed by its signing context. Give every signer a context, and dedicate its key material to one binding.

## Operator responsibilities

wasmCloud is one layer. Each layer below it must hold for the guarantees above to mean anything.

- **Node and OS.** Patch the kernel and node OS. Give mutually hostile tenants separate nodes, since wasmtime is the only layer between workloads on one host.
- **Container.** Keep the chart's pod hardening for hosts: non-root, a read-only root filesystem, all capabilities dropped, the `RuntimeDefault` seccomp profile, and no service account token. Set pod CPU and memory limits.
- **Kubernetes.** Restrict who may create `Workload` resources, and use admission policy to constrain `hostPath`, `allowedHosts` and similar grants. Apply `NetworkPolicy` to host pods.
- **Control plane.** Secure NATS with TLS and authentication, and restrict who may publish to `runtime.host.>`.
- **Supply chain.** Pin components by digest, and decide which registries a host may pull from.
- **wasmCloud host.** Use count modes only while migrating, and return to enforce once nothing would be refused. Name credential files the host can read with `--reserved-host-path`; the host already reserves the files its own flags and configuration name. Keep hosts current, since a wasmtime fix reaches you only through a release.

## See also

- [SECURITY.md](SECURITY.md): how to report a vulnerability, and how we disclose.
- [Capability](docs/security/capability-catalog.yaml) and [threat](docs/security/threat-catalog.yaml) catalogs: the host's attack surface and threats, in Gemara format.
- [wasmtime security](https://docs.wasmtime.dev/security.html), and [what wasmtime considers a vulnerability](https://docs.wasmtime.dev/security-what-is-considered-a-security-vulnerability.html).
