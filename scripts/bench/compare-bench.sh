#!/usr/bin/env bash
# Run a single bench against two refs back-to-back on the same host and emit
# a delta table. Used by .github/workflows/bench-compare.yml.
#
#   ./scripts/bench/compare-bench.sh <bench> <ref_a> <ref_b>
#
#   Each ref may be a sha, tag, branch (on the base repo), or a pull
#   request written "#123" / "pull/123" / "pr/123" — fork PRs included.
#   See resolve_sha below for how each form is resolved.
#
# Variance handling (per the design call — see scripts/bench/README.md §9.4):
#   - All benches: 3 interleaved runs per ref (a₁ b₁ a₂ b₂ a₃ b₃);
#     median of the three is what the delta is computed from.
#
# Side effects:
#   - Switches the working tree (git checkout --force, so any uncommitted
#     changes are discarded — this assumes the disposable CI checkout on
#     the bench host, not a developer's tree). Saves and restores the
#     original branch — or the commit, when started detached — on exit
#     (including failure) so a hung run doesn't strand the repo on a
#     comparison ref. Failures before the first checkout leave the tree
#     untouched.
#   - With WASMCLOUD_BENCH_TOOLCHAIN set, installs that toolchain and its
#     wasm targets through rustup.
#   - With WASMCLOUD_BENCH_FIXTURES_REF set, builds wash and the shared
#     guests under ${CARGO_TARGET_DIR}/bench-fixtures.
#   - Writes per-run snapshots to ${WASMCLOUD_BENCH_COMPARE_DIR:-/tmp/bench-compare}/{a,b}/.
#   - `bench-tools delta` (invoked at the end) writes the rendered
#     markdown delta to both stdout and ${WASMCLOUD_BENCH_COMPARE_DIR}/delta.md.
#     The workflow `cat`s delta.md into ${GITHUB_STEP_SUMMARY}.
#
# Does NOT push to S3 or update history.json — comparison runs are
# ephemeral and don't feed the trends timeline.

set -euo pipefail

bench="${1:?bench name required}"
ref_a="${2:?ref_a required (the baseline, typically 'main')}"
ref_b="${3:?ref_b required (the candidate)}"

: "${CARGO_TARGET_DIR:=/var/lib/bench/target}"
compare_dir="${WASMCLOUD_BENCH_COMPARE_DIR:-/tmp/bench-compare-${GITHUB_RUN_ID:-local}}"
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Repeat both wall-clock and instruction measurements: async scheduling and
# background work vary even when Valgrind counts the executed instructions.
# Override via WASMCLOUD_BENCH_COMPARE_ITERS=N for testing.
if [ -n "${WASMCLOUD_BENCH_COMPARE_ITERS:-}" ]; then
  iters="$WASMCLOUD_BENCH_COMPARE_ITERS"
else
  iters=3
fi
if ! [[ "$iters" =~ ^[1-9][0-9]*$ ]]; then
  echo "WASMCLOUD_BENCH_COMPARE_ITERS must be a positive integer" >&2
  exit 1
fi

# Resolve a ref to a full commit sha, accepting more than a literal revision:
#   * sha / tag / local branch  → used as-is.
#   * a base-repo branch name   → falls back to origin/<ref>. A
#     fetch-depth:0 checkout leaves every branch except the dispatch ref
#     only as a remote-tracking ref (refs/remotes/origin/*), and
#     `git rev-parse <bare-name>` never DWIMs a bare name to origin/<name>.
#   * a pull request "#123" / "pull/123" / "pr/123" → fetches
#     refs/pull/123/head from origin, which GitHub populates even for PRs
#     opened from a fork. This runs the fork's head commit on the bench
#     host — the same untrusted code a maintainer would run by pasting the
#     head sha, and still gated behind a manual workflow_dispatch (see the
#     workflow header comment for the trust rationale).
resolve_sha() {
  local ref="$1" num
  case "$ref" in
    '#'* | pull/* | pr/*)
      num="${ref#\#}"; num="${num#pull/}"; num="${num#pr/}"
      if ! [[ "$num" =~ ^[0-9]+$ ]]; then
        echo "invalid pull-request ref '${ref}' (expected #N, pull/N, or pr/N)" >&2
        return 1
      fi
      git fetch --quiet --no-tags origin "refs/pull/${num}/head" \
        || { echo "cannot fetch PR #${num} head from origin" >&2; return 1; }
      git rev-parse --verify --quiet 'FETCH_HEAD^{commit}'
      ;;
    *)
      git rev-parse --verify --quiet "${ref}^{commit}" \
        || git rev-parse --verify --quiet "refs/remotes/origin/${ref}^{commit}" \
        || { echo "cannot resolve ref '${ref}' locally or on origin" >&2; return 1; }
      ;;
  esac
}

# Resolve refs to full SHAs once so the rest of the script logs an unambiguous
# identifier even if a branch tip moves underneath us mid-run.
sha_a=$(resolve_sha "$ref_a")
sha_b=$(resolve_sha "$ref_b")
short_a=$(git rev-parse --short=12 "$sha_a")
short_b=$(git rev-parse --short=12 "$sha_b")
# Prefer the branch name over the commit it points at: `git rev-parse HEAD`
# yields a sha, and checking a sha back out lands detached — the exact state
# the cleanup trap below exists to avoid. Falls back to the sha when we
# started detached already, which is all that can be restored then.
saved_head=$(git symbolic-ref --quiet --short HEAD || git rev-parse HEAD)

mkdir -p "${compare_dir}/a" "${compare_dir}/b"

# shellcheck disable=SC1091
. "$HOME/.cargo/env" 2>/dev/null || true

# Controls are opt-in: ordinary comparisons keep each ref's compiler and guests.
rm -f "${compare_dir}/inputs.md"
if [ -n "${WASMCLOUD_BENCH_TOOLCHAIN:-}" ]; then
  export RUSTUP_TOOLCHAIN="$WASMCLOUD_BENCH_TOOLCHAIN"
  # RUSTUP_TOOLCHAIN overrides rust-toolchain.toml, targets list included, so
  # nothing else installs the wasm targets the fixture builds need.
  rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --no-self-update \
    --target wasm32-unknown-unknown --target wasm32-wasip1 --target wasm32-wasip2
  printf 'Common Rust toolchain: `%s`.\n' "$RUSTUP_TOOLCHAIN" > "${compare_dir}/inputs.md"
fi

run_bench="${script_dir}/run-bench.sh"
unset WASMCLOUD_BENCH_FIXED_FIXTURES
fixtures_ref="${WASMCLOUD_BENCH_FIXTURES_REF:-}"
if [ -n "$fixtures_ref" ]; then
  case "$bench" in
    http_invoke | service_http | gungraun) ;;
    *) echo "fixed HTTP fixtures are unsupported for ${bench}" >&2; exit 1 ;;
  esac
  fixtures_sha=$(resolve_sha "$fixtures_ref")
  # Refs without the xtask crate build their fixtures from build.rs during
  # `cargo bench`, which would overwrite the shared guests with their own.
  for sha in "$sha_a" "$sha_b" "$fixtures_sha"; do
    if ! git cat-file -e "${sha}:xtask" 2>/dev/null; then
      echo "shared fixtures need the xtask crate; ${sha:0:12} predates it" >&2
      exit 1
    fi
  done
  # Keep a runner that understands frozen guests when measuring older refs.
  cp "$run_bench" "${compare_dir}/run-bench.sh"
  run_bench="${compare_dir}/run-bench.sh"
fi

# Build bench-tools BEFORE switching the worktree, then invoke the binary
# at the absolute path cargo reports. If we relied on `cargo run` after
# each checkout we'd pick up whatever version of bench-tools lives at
# that ref — including the no-such-crate case for any ref older than
# this commit. The pinned path keeps the renderer constant across the
# two refs we're comparing.
#
# Discover the path via --message-format=json rather than hardcoding
# ${CARGO_TARGET_DIR}/debug/bench-tools, which is wrong under any of:
# build.target in .cargo/config.toml, custom profile, or a host-triple
# subdir injected by cross-compile toolchains.
#
# Debug build is deliberate. bench-tools does ~zero CPU work (parse a
# few JSON files, render markdown), so the release-mode perf delta is
# invisible next to the ~30 min comparison runs themselves. Debug
# builds ~3× faster than release on this host.
echo "building bench-tools…"
bench_tools=$(
  cargo build -p bench-tools --message-format=json-render-diagnostics \
    | jq -r 'select(.reason == "compiler-artifact"
                    and .target.name == "bench-tools"
                    and (.target.kind | index("bin")))
             | .executable' \
    | grep -v '^null$' \
    | tail -n1
)
if [ -z "$bench_tools" ] || [ ! -x "$bench_tools" ]; then
  echo "bench-tools binary not found after cargo build (got: '$bench_tools')" >&2
  exit 1
fi

# Always return the worktree to where it started — caller (the workflow or
# operator) shouldn't be surprised by detached HEAD on failure. Armed only
# here, right before the first checkout, so validation and build failures
# above exit without a forced checkout discarding edits in the tree. If the
# restore itself fails, log it loudly: the operator needs to know the
# worktree is in an unexpected state, otherwise the next local run picks
# up half-applied state from the comparison.
#
# --force for the same reason as the checkout in run_one: the tree is
# dirty by the time we get here (run-bench.sh and cargo's stale-lock
# repair both write into it), and a non-forcing checkout would refuse,
# stranding the host on a comparison ref.
cleanup() {
  rc=$?
  if ! git checkout --quiet --force "$saved_head" 2>/dev/null; then
    echo "::warning::failed to restore worktree to ${saved_head}; worktree may be on a comparison ref" >&2
  fi
  exit $rc
}
trap cleanup EXIT

if [ -n "$fixtures_ref" ]; then
  git checkout --quiet --detach --force "$fixtures_sha"
  export CARGO_TARGET_WASM32_WASIP2_LINKER="${CARGO_TARGET_WASM32_WASIP2_LINKER:-/usr/local/bin/wasm-component-ld}"
  linker_version=$("$CARGO_TARGET_WASM32_WASIP2_LINKER" --version)
  # Build wash from the fixtures ref in its own target dir: xtask reuses any
  # wash it finds there, and `wash build` adds its own adapter to P3 guests,
  # so a wash left over from another ref would change the guest bytes.
  fixtures_target="${CARGO_TARGET_DIR}/bench-fixtures"
  rm -f "${fixtures_target}/release/wash"
  CARGO_TARGET_DIR="$fixtures_target" cargo build -p wash
  wash_version=$("${fixtures_target}/debug/wash" --version)
  fixtures_help=$(CARGO_TARGET_DIR="$fixtures_target" cargo xtask build-fixtures --help)
  if [[ "$fixtures_help" != *NAMES* ]]; then
    echo "fixtures ref ${fixtures_sha:0:12} cannot build selected fixtures; use a ref that includes 711e2e441" >&2
    exit 1
  fi
  CARGO_TARGET_DIR="$fixtures_target" cargo xtask build-fixtures http-handler-p2 http-handler-p3 svc-http-proxy http-sleeper
  export WASMCLOUD_BENCH_FIXED_FIXTURES="${compare_dir}/fixtures"
  mkdir -p "$WASMCLOUD_BENCH_FIXED_FIXTURES"
  for fixture in http_handler_p2 http_handler_p3 svc_http_proxy http_sleeper; do
    cp "crates/wash-runtime/tests/wasm/${fixture}.wasm" "$WASMCLOUD_BENCH_FIXED_FIXTURES/"
  done
  {
    printf 'Guest fixture source: `%s` @ `%s`.\n' "$fixtures_ref" "$fixtures_sha"
    printf 'Guest fixture linker: `%s`.\n' "$linker_version"
    printf 'Guest fixture wash: `%s`.\n\n```text\n' "$wash_version"
    rustc --version --verbose
    (cd "$WASMCLOUD_BENCH_FIXED_FIXTURES" && sha256sum ./*.wasm)
    printf '```\n'
  } >> "${compare_dir}/inputs.md"
fi

step() { printf '\n=== %s ===\n' "$*"; }

# Snapshot the bench output dirs that exist (criterion and/or gungraun)
# into a numbered iteration dir under ${compare_dir}/{a,b}/. Wipes the
# live dirs afterwards so the next iteration starts clean (run-bench.sh
# also wipes, but doing it here guarantees no inter-iteration leak even
# if run-bench.sh changes later).
snapshot() {
  local side="$1" iter="$2"
  local dest="${compare_dir}/${side}/iter-${iter}"
  mkdir -p "$dest"
  for d in criterion gungraun; do
    if [ -d "${CARGO_TARGET_DIR}/${d}" ]; then
      cp -a "${CARGO_TARGET_DIR}/${d}" "${dest}/${d}"
    fi
  done
  local log="${CARGO_TARGET_DIR}/run-${bench}-${GITHUB_RUN_ID:-local}.log"
  if [ -f "$log" ]; then
    cp "$log" "${dest}/run.log"
  fi
}

# --force because the bench host's tree is a disposable CI checkout and is
# expected to be dirty between iterations: run-bench.sh writes into it, and
# checking out a ref whose lockfile predates the current cargo leaves a
# repaired Cargo.lock behind. Without --force the checkout aborts on those
# local modifications and the whole comparison fails partway through.
run_one() {
  local side="$1" sha="$2" iter="$3"
  step "[${side} iter ${iter}] checkout ${sha:0:12} and run ${bench}"
  git checkout --quiet --detach --force "$sha"
  # Each interleaved iteration contributes one process sample per side.
  WASMCLOUD_BENCH_SAMPLES=1 "$run_bench" "$bench"
  snapshot "$side" "$iter"
}

# Interleave so any thermal / cache drift over the run window splits between
# the two refs rather than landing entirely on one of them.
for i in $(seq 1 "$iters"); do
  run_one a "$sha_a" "$i"
  run_one b "$sha_b" "$i"
done

step "compute delta"
WASMCLOUD_BENCH_COMPARE_DIR="$compare_dir" \
WASMCLOUD_BENCH_SHORT_A="$short_a" WASMCLOUD_BENCH_REF_A="$ref_a" \
WASMCLOUD_BENCH_SHORT_B="$short_b" WASMCLOUD_BENCH_REF_B="$ref_b" \
WASMCLOUD_BENCH_NAME="$bench" WASMCLOUD_BENCH_ITERS="$iters" \
  "$bench_tools" delta

if [ -f "${compare_dir}/inputs.md" ]; then
  printf '\n' | tee -a "${compare_dir}/delta.md"
  tee -a "${compare_dir}/delta.md" < "${compare_dir}/inputs.md"
fi
