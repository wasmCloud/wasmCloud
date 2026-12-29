# Release Runbook

This guide is a runbook for maintainers preparing to release components of this monorepo.

wasmCloud v2 uses **tag-triggered automation** for all releases. Pushing a correctly formatted
tag to `main` kicks off the appropriate CI pipeline automatically. The tag itself is normally
pushed by the [release train](#release-cadence); manual tag pushes are reserved for the rare
case the train is offline (see [If the train is offline](#if-the-train-is-offline)).

## Release cadence

wasmCloud follows a **train release model**: a release is cut every two weeks on **Tuesday at
16:00 UTC**. Tuesday avoids the Monday catch-up window and the Friday/pre-weekend cliff, leaving
Wed–Thu as a buffer for any same-week follow-up patch.

- **No skip conditions.** The train leaves on schedule, holidays and US weekends included. If
  something is broken, we revert and re-cut, not skip. Predictability is the whole point.
- **Patch releases out-of-cycle are allowed at any time** for critical fixes. The cadence is a
  floor, not a ceiling. Trigger an out-of-cycle release via `workflow_dispatch` on
  [`release-train.yml`](.github/workflows/release-train.yml).
- **Single co-versioned release.** `wash`, `wash-runtime`, `runtime-gateway`, `runtime-operator`,
  and the `runtime-operator` Helm chart all ship under a single `vX.Y.Z` tag.
- **Mostly-push-button automation.** The train opens the PR, runs CI, waits for canary builds on
  the merge commit to pass, then pushes the immutable tag. Today, a maintainer still needs to
  approve the release PR before auto-merge fires (see [Approval expectation](#approval-expectation)).

### How the train works

1. [`release-train.yml`](.github/workflows/release-train.yml) runs on a weekly Tuesday cron with
   an ISO-week-parity gate that enforces the every-two-weeks cadence. `workflow_dispatch`
   bypasses the gate for off-cycle runs and accepts `bump` (patch/minor/major) or an explicit
   `version` input.
2. The job opens a `release/vX.Y.Z` branch with a patch-bump (default). It edits the workspace
   `Cargo.toml`, refreshes `Cargo.lock` via `cargo update --workspace` (with a sanity check that
   only workspace member entries change), and bumps `appVersion` in
   `charts/runtime-operator/Chart.yaml`. It then moves the
   [VEX assessments](vex/README.md) to the new version and lists them in the PR body.
   The prepared changes are saved as an immutable artifact before a separate job runs
   `cargo publish --dry-run --allow-dirty --locked` for both crates.
   That verification job has only `contents: read`, no persisted Git credentials, no OIDC,
   and no cache; dependency build scripts and proc macros execute there.
   Only after verification succeeds does a fresh runner obtain the Octo STS token,
   apply the original prepared changes, and push the release branch.
3. A PR labeled `release-train` is opened; the job enables **rebase auto-merge** (not squash —
   see [Why rebase merge](#why-rebase-merge)) and watches the PR's required checks. If checks
   fail, the job fails so a human can fix forward the same day.
4. The job then waits for the PR to actually merge. Once merged, the merge commit's subject is
   exactly `release: vX.Y.Z` (rebase preserves the branch's commit subject; no `(#NNN)`
   PR ref is appended). That subject is what `wash.yml`'s `canary-binaries` job keys off to run
   the matrix release build, and what `release-tag.yml` matches to identify a release commit.
   The train also requests private parser fuzzing on that exact merge commit.
   It does not wait for results, and a dispatch failure does not fail the train.
5. After the PR merges, [`release-tag.yml`](.github/workflows/release-tag.yml) fires via
   `workflow_run` and performs the **build-once-promote** flow:
   - Pins the merge commit the train recorded, so a later push to `main` can't change what
     is promoted, and refuses a commit that isn't on `main`. If the train couldn't record
     the commit, the train fails; dispatch `release-tag.yml` with `sha=<merge-sha>`.
   - Verifies that commit is a release commit and the workspace version matches.
   - Waits for the canary workflows (`wash`, `runtime-operator`, `runtime-gateway`, `charts`) on
     the merge commit to all conclude `success` — the artifact pipeline has built and tested
     this exact commit.
   - **Promotes** each canary container image: retags
     `ghcr.io/wasmcloud/{wash,runtime-gateway,runtime-operator}:sha-<merge-sha>` as `X.Y.Z`
     (OCI image tags are bare semver, no `v` prefix — that is the convention `docker pull`
     users expect). Same manifest digest, no rebuild — the bytes that passed canary CI are
     the bytes users pull.
     Promotion reads the digest records uploaded by successful canary runs on
     that SHA and checks existing release tags against those records on retries.
     The records are retained for 90 days. Missing records or a mismatched tag
     fail promotion, including during manual recovery.
     Recovery uses the image policy from the workflow revision, even when the
     release commit predates that policy.
   - **Re-attests** each promoted manifest digest (Sigstore-signed via Fulcio).
   - **Downloads** the canary-binaries artifacts from the wash.yml run that built them, attests
     them, and (after pushing the tag) creates the GitHub Release with those exact binaries.
   - Signs the annotated `vX.Y.Z` git tag with gitsign, verifies the workflow identity,
     and pushes it at the validated merge commit. **The tag is
     immutable**: the workflow never force-pushes, and a re-run that finds the tag already on
     origin is a no-op.
6. After pushing `vX.Y.Z`, `release-tag.yml` also signs, verifies, and pushes the
   `runtime-operator/vX.Y.Z` Go module tag (so module consumers never see it before the
   matching OCI release exists), then creates the GitHub Release with the promoted binaries,
   then dispatches Homebrew and runs winget update inline. All sequenced after canary
   validation.
7. The tag push triggers the remaining tag-listening workflows: `wash-runtime.yml` publishes the
   `wash-runtime` and `wash` crates to crates.io (idempotent on re-run: an already-published version is skipped), and
   `charts.yml`'s release job repackages the chart at `vX.Y.Z` (charts are templated and
   deterministic, so rebuild is acceptable here).

### Private fuzzing

After its PR merges, the release train dispatches a separate run in the private
[`wasmCloud/security-fuzz`](https://github.com/wasmCloud/security-fuzz) repository.
It sends the PR's merge commit SHA and a unique request ID, then returns without
polling. The dispatch step has a two-minute timeout and tolerates errors.
Neither dispatch failures nor campaign results block promotion. Private logs,
crash artifacts, generated corpora, and result evidence are available to
maintainers; public dispatch logs report no findings.

For an authentication failure, check the private repository's Octo STS access
and release-train trust policy. For a crash or build failure, inspect the private
run and follow the security process. Deploy reviewed control changes from
[`fuzz/private/`](fuzz/private/README.md). To retry a failed dispatch or cover a
manual release, dispatch the private `fuzz.yml` with the full release commit SHA.
Rerunning `release-tag.yml` does not request fuzzing.

### Why rebase merge

The release-train PR uses `gh pr merge --auto --rebase`, not `--squash`. With squash-merge,
GitHub appends ` (#NNN)` to the commit subject (e.g. `release: v2.0.6 (#1234)`), which
breaks the strict subject contract that `release-tag.yml` and `canary-binaries` rely on. With
rebase-merge, the branch's commit message is preserved verbatim — `release: v2.0.6` —
which is what those workflows match.

This requires "Allow rebase merging" enabled in repo settings (alongside "Allow auto-merge").

### Approval expectation

Today, branch protection on `main` requires a maintainer review on every PR, including
release-train PRs. The train will:

- Open the PR (auto)
- Wait for required CI to go green (auto)
- **Wait indefinitely (up to 2h timeout) for a maintainer's approval** — at which point
  auto-merge fires (auto from there)

Maintainers should treat release-train PRs as a normal review item: read the diff (only
`Cargo.toml`, `Cargo.lock`, `Chart.yaml`, and `vex/wasmcloud.openvex.json` should change),
confirm the version bump matches expectations, confirm each carried VEX statement still holds
(see [Release SBOMs](#release-sboms)), approve. If the PR sits unapproved past the 2h timeout, the train fails;
resolve and re-dispatch.

### Bumping minor or major

Patch is the default. To cut a minor or major release on the train, dispatch
`release-train.yml` manually with the `bump` input set to `minor` or `major`. Majo and minor bumps
should be coordinated with maintainers ahead of time (see [Versioning policy](#versioning-policy)).

### If the train is offline

If `release-train.yml` is broken or the bot can't push, do by hand what the train does. The
**commit subject must be exactly `release: vX.Y.Z`** — that is what triggers the
matrix binary build and is what `release-tag.yml` looks for to identify a release commit.

1. Bump the workspace version in `Cargo.toml` to `X.Y.Z` and `appVersion` in
   `charts/runtime-operator/Chart.yaml` to the same value. Run `cargo update --workspace`, then
   `node .github/scripts/release-vex.mjs --from PREVIOUS --to X.Y.Z`.
2. Commit with subject `release: vX.Y.Z`. Open a PR, get it reviewed, **rebase-merge**
   to `main` (rebase preserves the subject verbatim; squash-merge would append ` (#NNN)` and
   break `release-tag.yml`'s subject match).
3. Wait for canary builds on the merge commit to all succeed (`wash`, `runtime-operator`,
   `runtime-gateway`, `charts`, plus `canary-binaries` in `wash.yml`).
   Also dispatch `fuzz.yml` in `wasmCloud/security-fuzz` with
   `sha=FULL_RELEASE_COMMIT_SHA` to cover this manual release. Fuzzing runs
   independently and does not hold up publishing.
4. Re-run `release-tag.yml` from the Actions tab (**Re-run failed jobs** on the failed
   workflow_run instance), or dispatch it from `main` with the release commit:
   ```bash
   gh workflow run release-tag.yml --ref main -f sha=FULL_RELEASE_COMMIT_SHA
   ```
   Replace `FULL_RELEASE_COMMIT_SHA` with the validated release commit.
   Promotion only runs when the workflow ref is `refs/heads/main`, including manual dispatches.
   If `release-tag.yml` itself is unavailable, perform its work by hand:
   - Promote the canary OCI images (bare semver, no `v`):
     ```bash
     for img in ghcr.io/wasmcloud/{wash,runtime-gateway,runtime-operator}; do
       docker buildx imagetools create --tag "${img}:X.Y.Z" "${img}:sha-<MERGE_SHA>"
     done
     docker buildx imagetools create --tag ghcr.io/wasmcloud/wash:X.Y.Z-all-features \
       ghcr.io/wasmcloud/wash:sha-<MERGE_SHA>-all-features
     ```
   - Install [gitsign](https://github.com/sigstore/gitsign#installation), then sign and push
     the immutable annotated tag and the Go module tag:
     ```bash
     git config --local gpg.format x509
     git config --local gpg.x509.program gitsign
     git tag -s vX.Y.Z <MERGE_SHA> -m "Release vX.Y.Z"
     git tag -s runtime-operator/vX.Y.Z <MERGE_SHA> -m "Release runtime-operator/vX.Y.Z"
     git push origin vX.Y.Z runtime-operator/vX.Y.Z
     ```
     Only an organization administrator can push this break-glass tag.
     Local signing uses the maintainer's OIDC identity. Publish the expected identity and
     issuer through a trusted project channel, and document this exception in the release
     notes so users can verify it with the flags in [Verifying release tags](#verifying-release-tags).
   - Download the canary-binaries from the merge commit's `wash.yml` run and create the
     GitHub Release with them attached
     (`gh run download <RUN_ID> --pattern 'wash-*' --dir artifacts/`, then `gh release
     create vX.Y.Z artifacts/*/* --target <MERGE_SHA> --generate-notes`).
   - Dispatch the Homebrew tap update and run winget-releaser as documented in
     `release-tag.yml`.
5. On the `vX.Y.Z` tag push, `wash-runtime.yml` publishes the `wash-runtime` and `wash` crates
   (each skipped if already published) and `charts.yml` repackages and pushes the chart.

Do not bypass canary validation in step 3 — promoting a digest that hasn't passed canary defeats the
"tested what we're publishing" guarantee.

### Backport patch releases

To ship a fix for an older minor line (for example `2.14.1` after `main` has moved to 2.15),
cut the patch from a maintenance branch named `release-X.Y.x`. The train, the canary builds and
`release-tag.yml` all accept that branch, and only patch versions in its own `X.Y` line.

1. **Create the branch once per line**, from the line's first release tag:
   ```bash
   git switch -c release-X.Y.x vX.Y.0
   ```
   Then cherry-pick the CI commit that taught the workflows about maintenance branches, if
   `vX.Y.0` predates it. Pushes and dispatches on the branch run the branch's own workflow
   files; only `release-tag.yml` always runs from `main`. Push the branch.
2. **Protect it.** An organization administrator adds a ruleset for `refs/heads/release-*.*.x`
   before the first backport: restrict creation and updates to maintainers, block deletion
   and force pushes, require a reviewed pull request, require the `gate` and `gate-audit`
   checks, and require linear history. The octo-sts `release-backport` identity trusts any
   branch matching the pattern, so this ruleset is what keeps it to maintainers.
3. **Backport the fixes** through pull requests against `release-X.Y.x` (cherry-pick with
   `git cherry-pick -x`). The gate workflows run on those pull requests the same as on `main`.
4. **Run the train on the branch:**
   ```bash
   gh workflow run release-train.yml --ref release-X.Y.x
   ```
   The default `patch` bump is what you want; `version=X.Y.Z` also works if it is in the line.
   Minor, major and RC bumps are refused. The release PR targets `release-X.Y.x` and needs the
   same approval as on `main`.
5. **Dispatch fuzzing by hand.** The private fuzzing repository trusts the train on `main`
   only, so dispatch `fuzz.yml` in `wasmCloud/security-fuzz` with
   `sha=FULL_RELEASE_COMMIT_SHA`.
6. `release-tag.yml` then promotes the branch's canary images and binaries, signs the tag and
   creates the GitHub Release as usual. If this version is older than the newest GA release,
   the GitHub Release is not marked latest, and Homebrew, winget, the docs version and the
   TypeScript packages are left alone. Maintenance-branch pushes publish only `sha-` canary
   tags; the mutable `canary` tags and the `v2-canary` chart track `main`.

To recover a failed backport promotion, dispatch `release-tag.yml` from `main` and name the
branch:

```bash
gh workflow run release-tag.yml --ref main -f sha=FULL_RELEASE_COMMIT_SHA -f branch=release-X.Y.x
```

Forward-port the fix to `main` as well if it is not there already.

## Release artifacts at a glance

OCI image tags use bare semver (`X.Y.Z`); the git tag, GitHub Release, and Go module tag use `vX.Y.Z`.

| Component | What gets published on `vX.Y.Z` |
|-----------|---------------------------------|
| `wash` (CLI) | Cross-platform binaries with SLSA provenance, GitHub Release, `ghcr.io/wasmcloud/wash:X.Y.Z` (plus `:X.Y.Z-all-features`), Homebrew tap update, winget, [crates.io](https://crates.io/crates/wash) `X.Y.Z` (`cargo install wash`) |
| `runtime-gateway` | `ghcr.io/wasmcloud/runtime-gateway:X.Y.Z` |
| `runtime-operator` | `ghcr.io/wasmcloud/runtime-operator:X.Y.Z`, Go module tag `runtime-operator/vX.Y.Z` |
| Helm chart | `ghcr.io/wasmcloud/charts/runtime-operator:X.Y.Z` |
| `wash-runtime` (library crate) | [crates.io](https://crates.io/crates/wash-runtime) `X.Y.Z` |

All five ship from a single `vX.Y.Z` tag and are co-versioned.

### crates.io trusted publishing

`wash-runtime.yml` publishes `wash-runtime` and then `wash` with crates.io trusted publishing: the job exchanges its GitHub OIDC
token for a short-lived crates.io token through `rust-lang/crates-io-auth-action`, so no registry
token is stored in the repo. Each crate has a trusted publisher on crates.io configured for
repository `wasmCloud/wasmCloud`, workflow `wash-runtime.yml`, environment `release`.
Renaming the workflow file or the environment breaks publishing until the crates.io configuration is updated to match.
`wash` pins `wash-runtime` to the exact release version in the root `Cargo.toml`;
the train bumps that pin together with the workspace version.

The tag workflow first runs `cargo package --locked -p wash-runtime -p wash` on a read-only runner without OIDC or a cache.
After it succeeds, the publish job checks out the same tag on a fresh runner and runs `cargo publish --no-verify --locked` in dependency order.
It repackages from source rather than accepting files from the runner that executed dependency code.
Only the publish job enters the `release` environment and can request an OIDC token.

These repository settings are part of the publishing trust boundary and must remain configured:

- The [release tag creation ruleset](https://github.com/wasmCloud/wasmCloud/rules/28489429) restricts creation of `v*` tags.
  Only the Octo STS app (app ID `801323`) and organization administrators for break-glass recovery can bypass creation restrictions.
  GitHub grants this bypass to the app, not an individual Octo STS trust policy;
  other identities using the same app also depend on the environment approval below.
  The separate [release tags ruleset](https://github.com/wasmCloud/wasmCloud/rules/15801902) blocks updates, deletion, and force pushes,
  with only organization administrators allowed to bypass it.
  Keeping these rules separate prevents the app's creation bypass from allowing existing tags to be changed.
- The [release environment](https://github.com/wasmCloud/wasmCloud/settings/environments) allows only `v*` tags,
  requires approval from `wash-maintainers`, prevents self-review, and disables administrator bypass.
  Before approving, confirm that the tag was created by a successful `release-tag.yml` run on `main`
  and points to its validated release commit.
  For documented [manual recovery](#if-the-train-is-offline), verify the validated commit and the maintainer's expected signing identity instead.

Version, ancestry, or signature checks in a tag-triggered workflow cannot replace these settings:
a writer who can create a tag on an arbitrary commit also controls that commit's workflow file.

## Canary builds

On every merge to `main` (no tag required):

- `ghcr.io/wasmcloud/wash:canary` and `ghcr.io/wasmcloud/wash:sha-<full-sha>`
- `ghcr.io/wasmcloud/wash:canary-all-features` and `:sha-<full-sha>-all-features` (the
  `host-component-plugins` build the operator e2e runs)
- `ghcr.io/wasmcloud/runtime-gateway:canary` and `:sha-<full-sha>`
- `ghcr.io/wasmcloud/runtime-operator:canary` and `:sha-<full-sha>`
- Helm chart `runtime-operator:v2-canary`

The `sha-<full-sha>` tags are the stable handles `release-tag.yml` pins to — the `canary`
tag moves on every subsequent main push and would race the train.

The `canary-binaries` matrix job in `wash.yml` runs only on merge commits whose subject starts
with `release: v` (i.e. release-train PR merges). It produces the cross-platform `wash`
binaries as workflow artifacts that `release-tag.yml` later attests and attaches to the
GitHub Release. Skipped on every other main push to avoid burning ~7 runners on every merge.

## Build-once-promote and tested artifacts

The release flow is designed so that **the bytes users pull are the bytes that passed CI**:

- **Container images.** Canary builds publish multi-arch manifests pinned by `sha-<full-sha>`.
  `release-tag.yml` retags those exact digests as `X.Y.Z` via `docker buildx imagetools
  create`. No rebuild — same manifest, same content. The release tag is then re-attested.
- **wash binaries.** `canary-binaries` builds the matrix on the release commit (validated by
  `check`/`lint`/`runtime-operator-e2e`). `release-tag.yml` downloads those artifacts and
  attaches them to the GitHub Release directly, with a fresh SLSA attestation.
- **Helm chart.** Repackaged from source at the tag (`charts.yml`'s `release` job). Charts are
  deterministic templates; rebuild risk is low. (If we want bit-identical charts we'd add an
  ORAS-based retag step here, but it's not strictly necessary for safety.)
- **wash-runtime and wash crates.** Published from source at the tag (`wash-runtime.yml`), gated on the tag
  version matching the workspace version. The train bumps that version and canary CI validates it
  before the tag is pushed, and `release-train.yml` runs `cargo publish --dry-run` on the bump, so
  the published crates match what was tested. `cargo install wash` builds from source, so its
  binary is not the attested release binary.

### Image attestations

**Attestation is release-only.** Canary container pushes intentionally skip attestation —
users only ever pull tagged releases, so attesting every main commit's canary would just be
noise (and a pointless mint of Sigstore certificates). When `release-tag.yml` retags the
canary digest as `X.Y.Z`, it mints a fresh SLSA provenance attestation against the promoted
manifest digest, signed via Fulcio, linking that digest to the workflow run, source commit,
and runner. The binaries' provenance bundle is attached to each GitHub Release twice: as
`wash.sigstore.json`, and as `wash.intoto.jsonl` for tools that look for in-toto provenance by
that name, such as OpenSSF Scorecard.

User-facing verification instructions live in the
[release verification guide](https://wasmcloud.com/docs/verify-releases). It covers binary
and container provenance, the expected `release-tag.yml` signer workflow, and SPDX SBOM
verification. Keep consumer commands there.

### Release SBOMs

The release train moves each [VEX assessment](vex/README.md) to the new version with
`.github/scripts/release-vex.mjs`. It carries a statement for an ignored advisory only while
`Cargo.lock` still has every dependency version the statement names, and fails the train
otherwise. When a dependency update fixes an advisory and its `.cargo/audit.toml` ignore is
removed, the train records the statement as `fixed` for the new release, and normally drops it
from the next one. It cannot tell whether
the code paths or build features behind a `not_affected` conclusion changed, so approving the
release PR confirms each statement listed in its body still holds. Between releases,
`check-vex.mjs` warns on any PR that moves an assessed dependency; reassess it then. `release-tag.yml` checks
[`vex/wasmcloud.openvex.json`](vex/wasmcloud.openvex.json) before image promotion,
and stages a copy that also names each wash image by the index and platform digests it scanned,
since scanners match an image by digest.
It attests that copy with `actions/attest`, and attaches it and `wasmcloud.openvex.sigstore.json`
to every GitHub Release alongside the SBOMs. Release tags and assets retain past assessments.

Before promoting anything, `release-tag.yml` scans the downloaded canary binaries and the
`linux/amd64` and `linux/arm64` manifests of each image it is about to release, using
version-pinned Syft (`.github/scripts/release-sboms.mjs`). The shared `setup-syft` action
uses Anchore's SHA-pinned `download-syft` action to install Syft in the Actions tool cache.
The binary builds use `cargo-auditable`, and `canary-binaries` checks each binary's embedded
inventory at build time; the Chainguard Rust builder embeds the same metadata in wash images. No
binaries or images are rebuilt during promotion.

Each wash target gets an SPDX inventory. The Windows executable and ZIP share an inventory.
Each image platform gets its own inventory (`<image>-image-linux-<arch>.spdx.json`) and SBOM
attestation bound to the platform manifest digest, published to GHCR. The index keeps its
existing build provenance. All SPDX documents and SBOM Sigstore bundles are attached to the
GitHub Release. Documents are normalized to the release commit time and their download URL, so
a re-run produces the same bytes.

Missing Rust/Go dependency inventories or unexpected image platforms fail the release before
any image tag, attestation, or git tag is published. Recovery against older binaries without
embedded Rust metadata requires new canary artifacts; do not bypass the inventory check. A
new `canary-binaries` target needs a matching `release-binary-sbom` step; the release fails
before tagging when one is missing.

Image resolution and promotion live in `.github/scripts/release-images.mjs`. Run the release
script tests with `node --test .github/scripts/release-*.test.mjs`.

### Verifying release tags

`release-tag.yml` signs new `vX.Y.Z` and `runtime-operator/vX.Y.Z` annotated tags with
[gitsign](https://github.com/sigstore/gitsign). It uses GitHub Actions OIDC to obtain a
short-lived Fulcio certificate and records the signature in the Rekor transparency log.
No long-lived signing-key secret is required. The workflow verifies each new tag's signature,
certificate identity, and issuer before pushing it.

Install a current gitsign release using its
[installation instructions](https://github.com/sigstore/gitsign#installation), then fetch and
verify both tags (replace `vX.Y.Z` with the release version):

```bash
git fetch origin tag vX.Y.Z tag runtime-operator/vX.Y.Z
for tag in vX.Y.Z runtime-operator/vX.Y.Z; do
  gitsign verify-tag \
    --certificate-identity https://github.com/wasmCloud/wasmCloud/.github/workflows/release-tag.yml@refs/heads/main \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    "${tag}" || exit 1
done
```

Run this in a checkout whose `origin` is `https://github.com/wasmCloud/wasmCloud.git` (or its
SSH equivalent). Require a successful exit status for each tag. Keep the exact identity and
issuer checks: plain `git verify-tag` does not validate the expected Sigstore certificate
claims. GitHub currently displays gitsign signatures as **Unverified** because it does not
support Sigstore verification; use gitsign to verify them.

Existing tags are never replaced or re-signed. A rerun skips a tag already on origin, so an
older unsigned tag remains unsigned even if its counterpart is newly signed during recovery.
After the first release with both signatures verified, record its version here and use it as
the starting version in the Best Practices badge justification for `version_tags_signed`.
Confirm the certificate identity against the workflow run before publishing that evidence.
No first signed release has been recorded yet. Tag signatures cover the source revision;
verify binary and container attestations separately as described above.

### When canary fails post-merge

`canary-binaries` and the canary docker jobs only fire on push-to-main, not on the release-PR
itself (the matrix build is too expensive to run on every PR, and only release-train PRs need
it). That means a release commit can land on `main` and *then* fail the matrix build. When
this happens:

- `release-tag.yml` will fail at `Wait for canary builds on the merge commit` (stage
  `wait-for-canary`).
- The release commit is already on `main`, so `Cargo.toml`/`Cargo.lock`/`Chart.yaml` already
  show the bumped version.
- **Recovery: fix forward, do not revert.** Open a PR fixing the build issue with subject
  `release: vX.Y.Z` (same version — the bump is already in main). Rebase-merge it.
  The new merge commit on main will trigger a fresh canary; once it goes green, re-run
  `release-tag.yml` (workflow_dispatch, or just wait — `workflow_run` doesn't retrigger
  automatically, so manual re-dispatch is required).
- If the fix is large enough that you want a different version on the failed attempt, revert
  the release commit and run the train again with `bump=patch`. The `vX.Y.Z` git tag has not
  been pushed (release-tag never got past `wait-for-canary`), so versions are still available.

The train's "no skip" policy applies here too: don't try to dodge the failed canary by
pushing the tag manually. The promote-don't-rebuild guarantee depends on a green canary on
the exact merge commit.

### Tag immutability

- **Git tags** (`vX.Y.Z`) have [restricted creation](https://github.com/wasmCloud/wasmCloud/rules/28489429)
  and a separate [immutability ruleset](https://github.com/wasmCloud/wasmCloud/rules/15801902): no force push, no update, no delete. `release-tag.yml` checks `git ls-remote` before pushing and is a
  no-op if the tag exists.
- **OCI tags** are not registry-immutable on GHCR, but the workflow contract makes them so:
  only `release-tag.yml` writes `vX.Y.Z`, and the promote step skips if the OCI tag already
  exists. Hand-pushes to those tags should be blocked by package-level admin permissions —
  see [Repo prerequisites](#repo-prerequisites).
- **GitHub Release** is created at the tag with a fresh attestation for the binaries; if the
  release already exists, the workflow logs an error and the maintainer chooses whether to
  republish.

## Versioning policy

wasmCloud follows [Semantic Versioning](https://semver.org/):

- **Patch** (`X.Y.Z+1`): Bug fixes and backward-compatible changes.
- **Minor** (`X.Y+1.0`): New backward-compatible features.
- **Major** (`X+1.0.0`): Breaking changes. Coordinate with maintainers before bumping major.

Conventional commit prefixes used to categorize changes in release notes:

| Prefix | Type |
|--------|------|
| `fix:` | Bug fix |
| `feat:` | New feature |
| `feat!:` / `BREAKING CHANGE:` | Breaking change |
| `chore:`, `docs:`, `test:`, `refactor:` | Non-functional (no version bump implied) |

## Release candidates

The train cuts RCs the same way it cuts GA releases — same PR shape, same canary gating, same
build-once-promote, same immutable tag. The only differences are:

- Tag is `vX.Y.Z-rc.N` instead of `vX.Y.Z`.
- The GitHub Release is marked `prerelease: true` (so `gh release list` and the GitHub UI
  don't surface it as the project's "latest" release).
- `homebrew` and `winget` updates are skipped (those distros are for stable users).
- Everything else publishes: OCI images at `vX.Y.Z-rc.N` (with SLSA attestation), the Helm
  chart at `vX.Y.Z-rc.N`, the Go module tag `runtime-operator/vX.Y.Z-rc.N`, and the
  `wash-runtime` and `wash` crates at `X.Y.Z-rc.N` on crates.io.

### Cutting an RC

RCs are always cut via `workflow_dispatch` on `release-train.yml`. The biweekly cron only
cuts patches off GA — it never produces RCs.

| Want | Dispatch input |
|---|---|
| First RC of a new minor (e.g. `2.0.5` → `2.1.0-rc.1`) | `bump=rc` |
| Next RC iteration (e.g. `2.1.0-rc.1` → `2.1.0-rc.2`) | `bump=rc` |
| Finalize current RC (e.g. `2.1.0-rc.3` → `2.1.0`) | `version=2.1.0` |
| Major-version RC, or any non-standard version | `version=X.Y.Z-rc.N` |

The train auto-detects whether the current workspace version is GA or RC and picks the
right transition for `bump=rc`. Plain `bump=patch/minor/major` refuses to run when the
current version is an RC — finalize first by dispatching with the explicit `version`
override (the version is already in `Cargo.toml` on main, so the cut stays unambiguous).

### Typical RC cycle

```
2.0.5 (GA)
  └─ workflow_dispatch bump=rc        → 2.1.0-rc.1
  └─ canary CI green, soak 24h
  └─ workflow_dispatch bump=rc        → 2.1.0-rc.2  (after a fix)
  └─ canary CI green, soak 24h
  └─ workflow_dispatch version=2.1.0  → 2.1.0      (finalize; promote with no rebuild)
2.1.0 (GA)
  └─ next cron Tuesday: bump=patch    → 2.1.1
```

Each RC goes through the full canary-validate-then-promote pipeline, so an RC tag
(`v2.1.0-rc.1`) carries the same SLSA-attested bytes that the eventual GA tag will carry
if no fixes land in between. If a fix lands between the last RC and the finalize, that fix
gets its own canary cycle as part of the GA cut.

### What the cron does during an RC cycle

If a release commit on main is currently an RC (e.g. `2.1.0-rc.1`) when the Tuesday cron
fires, `bump=patch` will refuse with the error "current version is a release candidate;
finalize it by dispatching with version=X.Y.Z, or cut another RC with bump=rc." This is
intentional — the train won't bury an in-flight RC under a quiet patch. Maintainers should
respond by either:

- Dispatching `version=X.Y.Z` to finalize the in-flight RC into a GA, OR
- Dispatching `bump=rc` for the next RC iteration, OR
- Dispatching `version=X.Y.Z` for a different version if the RC was abandoned.

## Checklist after release

- [ ] All release workflows completed successfully in GitHub Actions
- [ ] GitHub Release is visible with correct binaries attached
- [ ] Both release tags pass the signature and identity checks in [Verifying release tags](#verifying-release-tags)
- [ ] Docker images are available on GHCR
- [ ] `wash-runtime` and `wash` crates are visible on crates.io ([wash-runtime](https://crates.io/crates/wash-runtime), [wash](https://crates.io/crates/wash))
- [ ] Homebrew tap updated (check [homebrew-wasmcloud](https://github.com/wasmCloud/homebrew-wasmcloud))
- [ ] Announce the release in [Slack](https://slack.wasmcloud.com) `#announcements`
