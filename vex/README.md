# wasmCloud VEX assessments

[`wasmcloud.openvex.json`](wasmcloud.openvex.json) supplements upstream vulnerability reports
with non-exploitability details for the advisories ignored in [`.cargo/audit.toml`](../.cargo/audit.toml).
It uses [OpenVEX 0.2.0](https://github.com/openvex/spec/blob/main/OPENVEX-SPEC.md) to address
[OSPS-VM-04.02](https://baseline.openssf.org/versions/2026-08-28#osps-vm-0402).

Each statement identifies an advisory, the release's wash binaries (`pkg:github` package URLs)
and wash images (`pkg:oci` package URLs), `not_affected` status, justification, and supporting
source/build evidence. The Go gateway and operator images do not contain these Rust dependencies.
Every advisory ignored in `.cargo/audit.toml` also needs an ignore in
[`osv-scanner.toml`](../osv-scanner.toml), with a reason that starts with `VEX not_affected:` and
links this file. When an advisory leaves `.cargo/audit.toml`, remove its `osv-scanner.toml`
ignore in the same pull request. The other `osv-scanner.toml` ignores cover examples, templates,
and test fixtures, outside released code, and need no statement.

The [security policy](../SECURITY.md#vulnerability-exploitability-exchange-vex) defines review
requirements. Before adding an ignore, assess its evidence and add a statement covering the
current release's products. Unconfirmed findings must not be suppressed as non-exploitable. Run:

```sh
node --test .github/scripts/check-vex.test.mjs .github/scripts/release-vex.test.mjs
node .github/scripts/check-vex.mjs
```

The check uses the runner's Python 3.11+ standard library to parse Cargo TOML. It requires a
statement for every Cargo audit ignore and checks coverage of the current release products.
It fails if `osv-scanner.toml` lacks an audit ignore, or keeps a released-code ignore that
`.cargo/audit.toml` dropped; an ignore counts as released code if its reason starts with `VEX`
or this file has a statement for it. The release train runs the same check with `--release`. It
warns when `Cargo.lock` no longer has a dependency version an ignored advisory's statement
names; reassess that statement in the same pull request. If the update fixes the advisory,
remove its ignore instead. It does not prove non-exploitability; maintainers must review the
evidence.

The release train runs `release-vex.mjs` to move each statement to the new version, and fails if
an assessed dependency of an ignored advisory moved. A `not_affected` statement whose ignore was
removed becomes `fixed` for the new release, naming the dependency versions it ships; the train
fails instead if `Cargo.lock` still has an assessed version. The release after that drops the
`fixed` statement, since the earlier release assets keep it. Two cases keep it longer: a fix
recorded in a release candidate carries to the final release, and `fixed` statements stay while
the file has no others, because OpenVEX requires at least one. The release pull request lists the
carried statements, and approving it confirms each still holds. A new binary target needs its
products added by hand.

Every GitHub Release includes `wasmcloud.openvex.json` and `wasmcloud.openvex.sigstore.json`
next to its SBOMs. Release tags and assets preserve past assessments. After downloading the
VEX file, verify that `release-tag.yml` on `main` attested it:

```sh
gh attestation verify wasmcloud.openvex.json --repo wasmCloud/wasmCloud \
  --cert-identity https://github.com/wasmCloud/wasmCloud/.github/workflows/release-tag.yml@refs/heads/main \
  --source-ref refs/heads/main \
  --predicate-type https://openvex.dev/ns/v0.2.0
```

Naming only the workflow is not enough: a copy of `release-tag.yml` dispatched from any other
branch signs with the same workflow path.

The released copy also names each wash image by its index digest and by each platform manifest
digest, with the same assessment as its tag.
It is a separate OpenVEX document whose `@id` is its release asset URL and whose version is 1.
Its document timestamps use the release commit time so reruns produce identical bytes;
each statement retains its original assessment timestamp.
Scanners such as Trivy match an image to a product by its manifest digest, not its tag,
so only the released copy applies to an image scan:

```sh
trivy image --vex wasmcloud.openvex.json ghcr.io/wasmcloud/wash:X.Y.Z
```
