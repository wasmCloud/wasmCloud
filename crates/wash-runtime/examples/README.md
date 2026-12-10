# Runtime examples

## Credential brokering from a Wasm WASI override plugin

[`http_credential_broker.rs`](http_credential_broker.rs) loads two separate Wasm components:
an HTTP application and a host plugin that exports `wasi:http/client@0.3.2`.
The plugin imports `wasmcloud:credential-broker/http-client@0.1.0` under the label `backend`
and forwards its exported `send` operation through that import.
The host binds `backend` to a bearer credential.
Neither Wasm component receives the token.

```text
application store            Wasm plugin store                  native host
wasi:http/client.send -----> exported send -> backend.send ----> credential broker -> mock API
```

The host loads the plugin through `ComponentHostPlugin`
and declares its WASI override with `with_wasi_overrides`.
The application opts in by declaring `wasi:http/client@0.3.0` in `host_interfaces`.
At runtime the host replaces that WASI client function with a call into the plugin's
separate, persistent store.
The generic resource bridge preserves native resource types during ownership transfers.
The HTTP host registers request and response adapters with `Engine::native_resources()`
to transfer their store-bound bodies and trailers without buffering.
The two Wasm binaries are never composed.

The application has only standard WASI HTTP imports.
The forwarding logic, broker import, error adaptation, and workload admission hook live in the Wasm plugin.

### Run

From the repository root, with the pinned Rust toolchain and `wash` available:

```sh
cargo xtask build-fixtures http-broker-plugin http-broker-caller
cargo run -p wash-runtime --features host-component-plugins --example http_credential_broker
```

The fixture builder fetches WIT dependencies from this checkout
and wraps the `wasm32-wasip1` modules as WASI 0.3 components.
The example starts a host on an available loopback port,
checks the requests below, and stops the host.
The transport is an in-process mock API, so it requires no external service, credentials, or TLS setup.
The mock receives and verifies the real token after the broker presents it;
it does not make an Internet request to `api.example.com`.

| Check | Expected result |
| --- | --- |
| `GET /allowed` | The mock API authenticates the host-held token; the application returns 200. |
| `GET /stream` | A 512 KiB request body crosses into the plugin, reaches the API, and streams back intact. |
| Header and trailer echoes | The API echoes its authorization value; the application sees `[redacted]` and an audit ID. |
| `GET /wrong-host` | 403; the request never reaches the API. |
| `GET /wrong-route` | 403; only paths under `/v1` are permitted. |
| `GET /wrong-method` | 403; the broker binding permits GET only. |
| `GET /own-credential` | 403; the application cannot supply its own authorization header. |
| `GET /unsupported-scheme` or `/missing-authority` | The Wasm override receives the request and returns a typed denial; the caller does not trap. |
| Rotate the host's leased token, then `/allowed` | 200 with the replacement token, without redeploying either component. |
| Revoke the lease, then `/allowed` | 403 without reaching the API. |
| Deploy an unentitled workload | The Wasm plugin rejects deployment in its workload lifecycle hook. |

Automated tests also verify that a workload without the opt-in retains the default host HTTP client,
and that a plugin without a broker grant fails to load:

```sh
cargo test -p wash-runtime --features host-component-plugins --example http_credential_broker
```

### Files to adapt

- [Wasm plugin world](../tests/fixtures/http-broker-plugin/wit/world.wit)
  and [implementation](../tests/fixtures/http-broker-plugin/src/lib.rs):
  export the WASI client, import the labeled credential broker,
  and check the host-attested workload in `on-workload-bind`.
- [Application world](../tests/fixtures/http-broker-caller/wit/world.wit)
  and [implementation](../tests/fixtures/http-broker-caller/src/lib.rs):
  send HTTPS requests through standard `wasi:http/client`.
- [Host](http_credential_broker.rs):
  register `WasmcloudBroker`, resolve the Wasm plugin's imports against it,
  declare the plugin's WASI override, and deploy the original application bytes.

The broker grant and audit identity belong to the Wasm plugin,
whose store has a host-attested plugin identity.
The host configures the plugin's owner explicitly through the component-plugin builder.
The broker policy matches that owner, namespace, and component identity.
The plugin decides which workloads may use that shared grant through its lifecycle export.
The application receives no broker import of its own,
and its ordinary egress allowlist remains empty.

For a real backend, supply a credential source and destination in the host's broker policy,
and use the host's network transport instead of `MockApi`.
Broker denials become `http-request-denied`, transport errors retain their WASI error,
and indeterminate outcomes become internal errors without an automatic retry.
The upstream is trusted with the credential:
response headers and trailers are scrubbed, but an upstream that echoes the token in its body
can disclose it to the Wasm components.

This example overrides WASIp3 HTTP egress.
Other WASI interfaces retain their existing host policies.
