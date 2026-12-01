# wasmCloud

[![Apache 2.0 License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)
[![GitHub Release](https://img.shields.io/github/v/release/wasmcloud/wasmCloud)](https://github.com/wasmcloud/wasmCloud/releases)
[![Slack](https://img.shields.io/badge/Slack-wasmcloud-4A154B?logo=slack)](https://slack.wasmcloud.com/)
[![OpenSSF Best Practices](https://www.bestpractices.dev/projects/6363/badge)](https://www.bestpractices.dev/projects/6363)
[![OpenSSF Baseline](https://www.bestpractices.dev/projects/6363/baseline)](https://www.bestpractices.dev/projects/6363)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/wasmCloud/wasmCloud/badge)](https://scorecard.dev/viewer/?uri=github.com/wasmCloud/wasmCloud)
[![CLOMonitor](https://img.shields.io/endpoint?url=https://clomonitor.io/api/projects/cncf/wasm-cloud/badge)](https://clomonitor.io/projects/cncf/wasm-cloud)

<p>
  <a href="https://www.cncf.io/projects/wasmcloud/">
    <img alt="CNCF Incubating" height="60" src="https://raw.githubusercontent.com/cncf/artwork/main/other/cncf-member/incubating/color/cncf-incubating-color.svg">
  </a>
</p>

**wasmCloud is a cloud native platform for running [WebAssembly](https://webassembly.org/) workloads across any cloud, Kubernetes, datacenter, or edge.**

Using wasmCloud, you can run microservices, functions, and agents as ultra-dense, deny-by-default bytecode sandboxes that are far more secure and efficient than traditional containers — *without* changing your operational model. Workloads are [WebAssembly components](https://wasmcloud.com/docs/overview/workloads/components) measured in kilobytes to low megabytes, starting in milliseconds, and portable across any conformant [WASI](https://wasi.dev/) runtime.

wasmCloud is a Cloud Native Computing Foundation [Incubating project](https://www.cncf.io/projects/wasmcloud/).

- **Documentation:** [wasmcloud.com/docs](https://wasmcloud.com/docs)
- **Quickstart:** [wasmcloud.com/docs/quickstart](https://wasmcloud.com/docs/quickstart)
- **Community:** [Slack](https://slack.wasmcloud.com/) · [Community meetings](https://wasmcloud.com/community/) · [GitHub Discussions](https://github.com/wasmCloud/wasmCloud/discussions)

## Why wasmCloud?

Containers default to **allow-by-default**: a container has broad access to the network, system calls, and environment variables unless something is explicitly blocked. Locking one down requires knowing everything it might try to do, then enforcing those restrictions from the outside.

WebAssembly components default to **deny-by-default**: a component can do nothing (no file I/O, network access, or system calls) unless a capability is explicitly granted. Capabilities are declared as language-agnostic [interfaces](https://wasmcloud.com/docs/overview/interfaces) in the component itself, so the security surface is small, visible, auditable, and enforced by the runtime rather than bolted on afterward.

wasmCloud runs WebAssembly components and manages their capabilities. You decide exactly which interfaces each component can access. Everything else is denied.

## What's in this repo

This is the wasmCloud monorepo. Other parts of the project such as documentation and language-specific resources for [TypeScript](https://github.com/wasmCloud/typescript) and [Go](https://github.com/wasmCloud/go) live in [separate repositories under the wasmCloud organization](https://github.com/wasmCloud).

| Path | Description |
| --- | --- |
| [`crates/wash`](./crates/wash/) | **Wasm Shell (`wash`)** — the CLI for scaffolding, building, and publishing WebAssembly components, and for running a local development host. |
| [`crates/wash-runtime`](./crates/wash-runtime/) | **`wash-runtime`** — the embeddable Rust runtime that powers `wash dev`, the cluster host, and custom embedded hosts. Wraps Wasmtime with a plugin-based capability model. |
| [`runtime-operator/`](./runtime-operator/) | **Runtime Operator** — Kubernetes operator that reconciles wasmCloud CRDs (`Host`, `Workload`, `WorkloadDeployment`, `WorkloadReplicaSet`, `WorkloadDaemonSet`, `Artifact`) and schedules workloads onto host pods via NATS. |
| [`runtime-gateway/`](./runtime-gateway/) | **Runtime Gateway** — HTTP gateway that proxies traffic to host pods. *Deprecated as of 2.0.3*; routing is now handled by the operator via EndpointSlices on standard Kubernetes Services. The chart still installs the gateway by default for backwards compatibility (set `gateway.enabled: false` to skip). |
| [`charts/runtime-operator/`](./charts/runtime-operator/) | Helm chart for installing the operator, host runtime, and (optionally) NATS as a single release. |
| [`proto/`](./proto/) | Protobuf definitions for control-plane messages exchanged between the operator and hosts over NATS. |
| [`templates/`](./templates/) | Rust project templates consumed by `wash new` (`http-hello-world`, `http-handler`, `http-kv-handler`, `service-tcp`, etc.). |
| [`examples/`](./examples/) | Reference component projects (`blobby`, `grpc-hello-world`, `otel-config`, `qrcode`, persistent-storage variants). Built and pushed to `ghcr.io/wasmcloud/components/*` by CI. |
| [`deploy/`](./deploy/) | `kind` and `k3s` configurations for local clusters. |
| [`wit/`](./wit/) | Top-level WIT definitions shared across the project (messaging, secrets). |

## Install

### Wasm Shell (`wash`)

**macOS / Linux:**

```bash
curl -fsSL https://wasmcloud.com/sh | bash
```

**Windows (PowerShell):**

```powershell
iwr -useb https://wasmcloud.com/ps1 | iex
```

**Homebrew:**

```bash
brew install wasmcloud/wasmcloud/wash
```

**winget:**

```powershell
winget install wasmCloud.wash
```

**crates.io:**

```bash
cargo install --locked wash
```

This builds from source.
Versions of `wash` on crates.io below 2.0 are the previous CLI;
`wash --version` should report 2.x.

**From source:**

```bash
git clone https://github.com/wasmcloud/wasmCloud.git
cd wasmCloud
cargo install --path crates/wash
```

Verify:

```bash
wash -V
```

For details and options, see the [Installation guide](https://wasmcloud.com/docs/installation).
Verify downloaded binaries, images, and SBOMs with the [Release verification guide](https://wasmcloud.com/docs/verify-releases).

### wasmCloud on Kubernetes

Install the operator (and a bundled NATS) from the OCI Helm chart, applying the recommended overlay that disables the deprecated Runtime Gateway and routes HTTP via standard Kubernetes Services:

```bash
helm install wasmcloud oci://ghcr.io/wasmcloud/charts/runtime-operator \
  --namespace wasmcloud --create-namespace \
  -f https://raw.githubusercontent.com/wasmCloud/wasmCloud/refs/heads/main/charts/runtime-operator/values.local.yaml
```

For a local `kind` cluster, the deploy assets and full walkthrough live at [wasmcloud.com/docs/installation](https://wasmcloud.com/docs/installation#install-wasmcloud-on-kubernetes).

`helm upgrade` does not install or update CRDs. Apply the chart's CRDs before upgrading. If a kind a release adds is missing, the operator runs without its controller and restarts itself within 30 seconds of the CRD being applied:

```bash
helm pull oci://ghcr.io/wasmcloud/charts/runtime-operator --version <version> --untar --untardir /tmp/wasmcloud-chart
kubectl apply --server-side -f /tmp/wasmcloud-chart/runtime-operator/crds/
helm upgrade wasmcloud oci://ghcr.io/wasmcloud/charts/runtime-operator --version <version> --namespace wasmcloud
```

## Quickstart

Requires the [Rust toolchain](https://www.rust-lang.org/tools/install) and `rustup target add wasm32-wasip2`.

```bash
# Scaffold a new component
wash new https://github.com/wasmCloud/wasmCloud.git \
  --subfolder templates/http-hello-world \
  --name hello
cd hello

# Run in a hot-reload development loop
wash dev
```

In another terminal:

```bash
curl localhost:8000
# Hello from wasmCloud!
```

For a full walkthrough (component development, persistent storage, Kubernetes deployment), see [wasmcloud.com/docs/quickstart](https://wasmcloud.com/docs/quickstart).

Outbound HTTP and gRPC apply the host's address policy after resolving a permitted hostname.
For HTTP-only local backends, explicitly grant a URL such as `http://localhost:3000` in `allowedHosts` and enable host loopback.
For shared HTTP and raw socket access, use `host.wasmcloud.internal` with an `allowedHostLoopbackPorts` grant and an `allowedHosts` entry for HTTP;
see the [HTTP egress breaking-change release note](docs/release-notes/http-egress-address-policy.md) for migration instructions, including `wash dev`.

## The platform

The wasmCloud platform has three primary parts, all developed in this repository:

- **[Wasm Shell (`wash`) CLI](https://wasmcloud.com/docs/wash)** — develop and publish components from any language that targets WASI Preview 2 (Rust, Go, TypeScript, Python, and more).
- **[Runtime (`wash-runtime`)](https://wasmcloud.com/docs/runtime)** — the embeddable Rust runtime and host API. Use it via `wash dev`, run it as a cluster host managed by the operator, or [build a custom host](https://wasmcloud.com/docs/runtime/building-custom-hosts) for embedded and edge scenarios.
- **[Kubernetes Operator (`runtime-operator`)](https://wasmcloud.com/docs/kubernetes-operator)** — runs wasmCloud infrastructure as standard Kubernetes resources. Auto-scaling, observability, GitOps, and RBAC all work through your existing tooling.

The runtime exposes capabilities through three mechanisms:

- **Built-in via `wasmtime-wasi`** — `wasi:filesystem`, `wasi:clocks`, `wasi:random`, `wasi:io`, `wasi:sockets`, `wasi:cli`.
- **Ingress** (`Ingress`) — `wasi:http` (client and server).
- **Host plugins** (`with_plugin()`, feature-flagged in-memory and NATS-backed variants) — `wasi:keyvalue`, `wasi:blobstore`, `wasi:config`, `wasi:logging`, `wasmcloud:messaging`.

Hosts can be extended with additional custom plugins at build time. See [Creating Host Plugins](https://wasmcloud.com/docs/runtime/creating-host-plugins).

## `wash` commands

| Command | Description |
| --- | --- |
| `wash build` | Build a Wasm component using the language toolchain configured in `.wash/config.yaml`. |
| `wash completion` | Generate shell completion scripts (bash, zsh, fish, PowerShell). |
| `wash config` | View and manage `wash` configuration. |
| `wash dev` | Hot-reload development loop with an embedded host. |
| `wash host` | Run a cluster host (`washlet`) that surfaces the `wash-runtime` API over NATS. |
| `wash new` | Scaffold a new project from a git repository or local subfolder. |
| `wash oci` | Push or pull Wasm components to/from an OCI registry. |
| `wash update` | Self-update `wash` to the latest release. |
| `wash wit` | Manage WIT dependencies. |

Run `wash --help` or `wash help <command>` for detailed usage.

Workload `emptyDir` volumes use a private scratch root at `wasmcloud/scratch` under the host user's cache directory.
Set `wash host --scratch-root <path>` or `WASH_SCRATCH_ROOT` to choose another location.
The scratch root remains reserved: `hostPath` volumes containing the cache directory (such as `$HOME`) are now refused where `/tmp` was with the old default.
On Unix, an existing root must belong to the host user with private permissions (`0700`),
and the root itself cannot be a symlink.
An unsafe root disables `emptyDir` volumes; the host logs the reason.
Choose a trusted parent directory that other users cannot modify so the root cannot be replaced.
Each workload's scratch is removed when it stops, and a restarted host reclaims scratch left by crashed hosts at the same root.
Scratch left at the previous defaults under the system temporary directory or the wash cache's `scratch` directory must be removed separately after the old hosts stop.

The Kubernetes chart's default `HOME=/tmp` places scratch at `/tmp/.cache/wasmcloud/scratch` on its writable `emptyDir` volume,
so the host can run without root privileges and with a read-only root filesystem.
For a custom mounted volume, set `scratchRoot` to a private child directory, such as `/scratch/workloads`, rather than the mount root.
For persistent volumes, retain `runtime.podSecurityContext.fsGroupChangePolicy: OnRootMismatch`
to avoid recursively adding group permissions to private directories on remount.
Storage drivers that apply ownership themselves must preserve the scratch root's ownership and private permissions.

### Ingress TLS rotation and client trust

`wash host --tls-reload-interval=30s` reloads the configured serving certificate, key, and optional client CA bundle.
The minimum interval is `1s`; omitting it reads the files once at startup.
`wash dev` uses `dev.tls_reload_interval`, and the runtime chart uses `http.tls.reloadInterval` (default `30s`, empty to disable).

A failed reload logs a warning and keeps the running configuration.
**To revoke a client CA, replace the bundle with one that excludes that CA.**
Deleting the CA file, or replacing it with one that holds no certificates, rejects every client once two reloads in a row see it, until a bundle with certificates loads.
A malformed CA file is logged as an error and leaves the previous CA trusted until a valid replacement loads or the host stops.
CA changes also require a readable serving certificate and key that build a valid TLS configuration.
An unreadable or invalid key, or an invalid replacement certificate chain (including an expired one), keeps the previous CA trusted even if the CA file is deleted.
Restore valid serving files or stop the host to revoke trust in that case.
An unchanged serving certificate that has expired does not block CA changes.
Reloading affects new connections; close existing connections or restart the host to end their negotiated trust.
At startup, a missing or empty CA file stops the host.

The host removes the `X-Workload-Id` header from requests whose peer did not present a client certificate the listener verified.
Requests between co-located workloads (local routing) always lose it.
With a client CA configured, every caller holding a verified certificate keeps it by default.
If the CA also issues workload certificates, restrict this trust to gateway identities:
use `wash host --tls-gateway-identity=gateway.example.test --tls-gateway-identity=spiffe://example.test/gateway`
alongside `--tls-cert-path`, `--tls-key-path`, and `--tls-ca-path`.
For `wash dev`, set `dev.tls_gateway_identities = ["spiffe://example.test/gateway"]` alongside the TLS paths.
The runtime API exposes `TlsConfig::with_gateway_identities`.
Each entry must exactly match a DNS or URI SAN in the verified leaf certificate;
matching is case-sensitive and does not expand wildcards, match prefixes, or fall back to the common name.
Other verified clients can still send requests, but all their `X-Workload-Id` headers are removed before routing.
An explicitly empty allowlist in dev configuration or the runtime API trusts no client's header.
Omitting the allowlist preserves trust in every CA-verified client, so use a dedicated gateway CA or configure the allowlist when sharing a CA with workloads.
The runtime gateway connects to hosts over plain HTTP, so workloads behind it do not receive the header today.

Rust callers using exhaustive `DevConfig` or `HostCommand` struct literals must initialize the new `tls_gateway_identities` field.
Use `None` for `DevConfig` or `Vec::new()` for `HostCommand` to preserve the previous behavior.
`DevConfig` callers using `..Default::default()` need no changes.

### Shell completion

<details>
<summary>Zsh</summary>

```shell
mkdir -p ~/.zsh/completion
wash completion zsh > ~/.zsh/completion/_wash
```

Add to `~/.zshrc`:

```shell
fpath=(~/.zsh/completion $fpath)
autoload -Uz compinit && compinit
```

</details>

<details>
<summary>Bash</summary>

```shell
. <(wash completion bash)
```

</details>

<details>
<summary>Fish</summary>

```shell
mkdir -p ~/.config/fish/completions
wash completion fish > ~/.config/fish/completions/wash.fish
```

</details>

<details>
<summary>PowerShell</summary>

```powershell
wash completion powershell > $env:UserProfile\Documents\WindowsPowerShell\Scripts\wash.ps1
```

</details>

## Building from source

This is a Cargo workspace targeting Rust `1.91.0+` (edition 2024) for the Rust crates and Go `1.27.0` for the operator and gateway.

```bash
# Build the default workspace members (wash CLI by default)
cargo build

# Build everything
cargo build --workspace
```

The `wash-runtime` integration tests and benchmarks load precompiled wasm fixtures. You can build the
fixtures with the  `xtask` runner.

> [!WARNING]
> As the current version of `wasm-component-ld` that is in use in upstream Rust is
> older and does not support certain Component Model features that wasmCloud does,
> `cargo xtask build-fixtures` can fail with `decoding custom section ... invalid
> leading byte`. In that case, install `wasm-component-ld`:
>
> ```console
> cargo install wasm-component-ld
> ```
> (consider also using `cargo binstall` if you have it installed)
>
> Once you have `wasm-component-ld` installed (any version greater than 0.5.24),
> you can convince `cargo` to use it by settting the following environment variable
> ```console
> export CARGO_TARGET_WASM32_WASIP2_LINKER=$HOME/.cargo/bin/wasm-component-ld
> ```

```bash
# export CARGO_TARGET_WASM32_WASIP2_LINKER=$HOME/.cargo/bin/wasm-component-ld
cargo xtask build-fixtures
cargo test
```
(NOTE: you do not have to use a modified linker for anything other than building fixtures)

Remember to rebuild the fixtures if you change any code `crates/wash-runtime/tests/fixtures/`.

For Go components (operator, gateway), see their respective `README.md` files and `make` targets.

See [`CONTRIBUTING.md`](./CONTRIBUTING.md) for code conventions, error handling expectations, and the PR process.

## Releases

Releases ship every two weeks: each Tuesday at 16:00 UTC on the train's cycle, the next `vX.Y.Z` is cut from `main` automatically. Anything merged before the train leaves ships in that release. See [`RELEASE_RUNBOOK.md`](./RELEASE_RUNBOOK.md) for the full cadence and procedure.

## Project documentation

- [`ARCHITECTURE.md`](./ARCHITECTURE.md) — the parts of wasmCloud, its actors, and what happens when a workload runs
- [`API.md`](./API.md) — the external interfaces and where each is defined
- [`CONTRIBUTING.md`](./CONTRIBUTING.md) — how to contribute, code style, and PR conventions
- [`CONTRIBUTION_LADDER.md`](./CONTRIBUTION_LADDER.md) — contributor → maintainer progression
- [`GOVERNANCE.md`](./GOVERNANCE.md) — project governance and decision-making
- [`MAINTAINERS.md`](./MAINTAINERS.md) — current maintainers by area
- [`SECURITY.md`](./SECURITY.md) — vulnerability reporting and security policy
- [`ROADMAP.md`](./ROADMAP.md) — quarterly roadmap process
- [`RELEASE_RUNBOOK.md`](./RELEASE_RUNBOOK.md) — release cadence and runbook

## Community

- [**Slack**](https://slack.wasmcloud.com/) — the primary place for real-time discussion
- [**Community meetings**](https://wasmcloud.com/community/) — weekly, recorded, all welcome
- [**GitHub Discussions**](https://github.com/wasmCloud/wasmCloud/discussions) — long-form questions and roadmap input
- [**Issues**](https://github.com/wasmCloud/wasmCloud/issues) — bug reports and feature requests (the [`good-first-issue` label](https://github.com/wasmCloud/wasmCloud/issues?q=is%3Aopen+is%3Aissue+label%3A%22good+first+issue%22) is a good place to start)
- [**Security**](./SECURITY.md) — report vulnerabilities privately to `security@wasmcloud.com`

## Further reading

- [WebAssembly Component Model](https://component-model.bytecodealliance.org/)
- [WASI Preview 2](https://github.com/WebAssembly/WASI/blob/wasi-0.2/docs/Preview2.md)
- [Wasmtime](https://wasmtime.dev/)
- [NATS](https://nats.io/)

## License

This project is licensed under the Apache License 2.0 — see the [LICENSE](LICENSE) file for details.
