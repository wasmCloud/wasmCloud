# S3 credential broker

An HTTP component that reads and writes an S3 object through `wasi:blobstore`.
The host resolves the AWS keys from its environment, keeps them in its blobstore binding,
and signs S3 requests on the component's behalf.
The component receives blobstore resources and object bytes.

```text
HTTP client → component → wasi:blobstore → host S3 backend → S3
                                             ↑
                                 secretFrom: s3-credentials
```

This demonstrates credential brokering through a host capability.
The component imports no secrets API, receives no AWS keys in its environment,
and needs no outgoing HTTP or socket access to S3.
`workloadConfig: deny` prevents workload configuration from replacing the host's credentials or endpoint.
S3 IAM or bucket policy controls which buckets and objects those credentials can access;
the binding does not itself impose a bucket allowlist.

## Prerequisites

- `wash` built from this repository with its default `wasm_component_model_implements` feature enabled.
- Rust with the `wasm32-wasip2` target (`rustup target add wasm32-wasip2`).
- Docker and the AWS CLI for the local walkthrough.

## Create a project

```shell
wash new https://github.com/wasmCloud/wasmCloud.git \
  --name s3-credential-broker --subfolder templates/s3-credential-broker
cd s3-credential-broker
```

## Run locally with RustFS

In the terminal where you will run `wash dev`, set these demonstration credentials.
Use them only for this local server:

```shell
export AWS_ACCESS_KEY_ID=wash-demo
export AWS_SECRET_ACCESS_KEY=wash-demo-secret
export AWS_DEFAULT_REGION=us-east-1
unset AWS_SESSION_TOKEN AWS_SECURITY_TOKEN

docker run --detach --rm --name wash-s3-demo \
  -p 127.0.0.1:9000:9000 \
  -e RUSTFS_ACCESS_KEY="$AWS_ACCESS_KEY_ID" \
  -e RUSTFS_SECRET_KEY="$AWS_SECRET_ACCESS_KEY" \
  rustfs/rustfs:1.0.1
```

Wait for the server to accept requests, then provision the bucket outside the component:

```shell
aws --endpoint-url http://127.0.0.1:9000 s3api create-bucket \
  --bucket credential-broker-demo
wash dev
```

The host reads the keys through the top-level `secrets.s3-credentials.fromEnv` declaration.
Only `dev.plugins[].secretFrom` references that source;
the workload has no `secretFrom` or environment declaration.
The local HTTP endpoint and loopback permission belong to the host plugin.
The component's `allowedHosts` list is empty.

In another terminal:

```shell
# Before the first write: 404 Object not found.
curl -i http://127.0.0.1:8000/object

# Store hello.txt in credential-broker-demo: 201 Created.
curl -i -X PUT --data-binary 'hello through the credential broker' \
  http://127.0.0.1:8000/object

# Read it through the component: 200 with the same bytes.
curl http://127.0.0.1:8000/object
```

To confirm the object reached S3, run this in a terminal with the same AWS variables:

```shell
aws --endpoint-url http://127.0.0.1:9000 s3api get-object \
  --bucket credential-broker-demo --key hello.txt /tmp/broker-hello.txt
cat /tmp/broker-hello.txt
```

Stop `wash dev` with Ctrl-C and remove the local server when finished:

```shell
docker stop wash-s3-demo
```

## Use AWS S3

Provision a bucket and grant the host credentials `s3:ListBucket` on that bucket
and `s3:GetObject` and `s3:PutObject` on its objects.
Change `BUCKET` in `src/lib.rs` to your bucket name.
Set the AWS key variables in the environment that launches `wash`.
For temporary credentials, also export `AWS_SESSION_TOKEN` and add it to `secrets.s3-credentials.fromEnv`.

Replace the local plugin configuration in `.wash/config.yaml` with your region and its HTTPS endpoint:

```yaml
dev:
  address: 127.0.0.1:8000
  plugins:
    - id: wasi-blobstore-multiplexed
      workloadConfig: deny
      config:
        backend: s3
        region: us-east-1
        endpoint: https://s3.us-east-1.amazonaws.com
      secretFrom:
        - s3-credentials
      allowedHosts:
        - s3.us-east-1.amazonaws.com:443
      allowedIpNameLookups:
        - s3.us-east-1.amazonaws.com
```

Keep the existing `dev.host_interfaces` list, top-level secret source, and workload settings.
The backend uses path-style requests, so the bucket name stays out of the endpoint hostname.
Restart `wash dev` after changing the host credentials; these keys are resolved at bind time.

For `wash host`, put the same plugin entry under `host.plugins` in the operator's host configuration
and keep the secret source there.
The workload declares only its `wasi:blobstore` interfaces, with no backend configuration or credentials.

## Build and behavior

```shell
wash build
```

The output is `target/wasm32-wasip2/release/s3_credential_broker.wasm`.
Building does not need S3 credentials or a running S3 server.

`PUT /object` replaces `credential-broker-demo/hello.txt`; `GET /object` reads it.
Other paths return 404 and other methods return 405.
Uploads are limited to 1 MiB, including chunked requests, and oversized bodies return 413.
Malformed request bodies return 400; storage failures return 502.
The template buffers accepted upload bodies before writing to S3.
Bucket creation and deletion remain outside the component.

Run the upload handling regression tests after fetching the WIT dependencies:

```shell
wash wit fetch
cargo test --locked
```
