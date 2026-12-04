#!/usr/bin/env bash
# Run a single bench from crates/wash-runtime/benches/. Captures the full
# bench output to a log file under $CARGO_TARGET_DIR so bench-push-results.mjs can
# archive it next to the bench data.
#
# Benchmark families share this script:
#   - criterion benches (http_invoke, service_http, wasmtime_baseline,
#     wasmtime_serve, ids, loopback_lease) write to $CARGO_TARGET_DIR/criterion/.
#   - density benches (scale_density) write a list of
#     bench_tools::density::Report to $CARGO_TARGET_DIR/density/<bench>.json,
#     which `bench-tools jsonl` and `summary` read.
#   - the pressure bench (memory_pressure) runs through `bench-tools
#     memory-pressure`, which writes a list of bench_tools::pressure::Report
#     to $CARGO_TARGET_DIR/pressure/<bench>.json for the same commands.
#   - gungraun benches (gungraun, gungraun_plugin) write to $CARGO_TARGET_DIR/gungraun/
#     and are pinned to the isolated CPU (set by hetzner-postinstall.sh
#     via isolcpus=) so that scheduler interference doesn't leak into
#     instruction counts. valgrind serializes threads, so single-core
#     pinning doesn't hurt throughput.
#
# Side effects:
#   - Creates $CARGO_TARGET_DIR/.bench-start-${bench} (mtime marker).
#     `bench-tools jsonl` filters by `-newer` against this marker so
#     stale data from previous runs of *other* benches isn't emitted as
#     the current bench (otherwise the persistent target dir leaks across
#     bench types).

set -euo pipefail

# Bench name validation lives in the workflow_dispatch `choice` input
# (see .github/workflows/bench.yml). cargo bench will surface a clear
# "no bench target named X" error if anything else is passed, so we
# avoid maintaining the bench list in two places.
bench="${1:?bench name required}"

samples=1
if [[ "$bench" == gungraun* ]]; then
  samples="${WASMCLOUD_BENCH_SAMPLES:-3}"
  if ! [[ "$samples" =~ ^[1-9][0-9]*$ ]]; then
    echo "WASMCLOUD_BENCH_SAMPLES must be a positive integer" >&2
    exit 1
  fi
fi

# Benches that take arguments after the bench name: memory_pressure's runner
# flags, and scale_density's flavour filters and presets. Any other bench
# refuses them.
args_benches="memory_pressure scale_density"

# `run-bench.sh --takes-args <bench>` exits 0 when this script passes
# arguments on to <bench>, and 1 otherwise, without running anything.
# bench-run.yml asks before it runs a bench with arguments.
if [ "$bench" = --takes-args ]; then
  if [[ " $args_benches " == *" ${2:?bench name required} "* ]]; then
    exit 0
  fi
  exit 1
fi

# scale_density's presets (`Preset` in benches/scale_density/settings.rs).
# Each sets its own memory mode and reservation, and refuses the sweep's.
scale_density_presets="max-scale"

if [ "$#" -gt 1 ] && [[ " $args_benches " != *" $bench "* ]]; then
  echo "${bench} takes no arguments, got: ${*:2}" >&2
  exit 1
fi

# shellcheck disable=SC1091
. "$HOME/.cargo/env"

# Use the linker installed by provision.yml for every nested fixture build,
# including on runners registered before install-runner.sh configured Cargo.
# An explicit caller override still wins. Installing a binary on PATH alone
# does not replace Rust's older bundled wasm32-wasip2 linker.
export CARGO_TARGET_WASM32_WASIP2_LINKER="${CARGO_TARGET_WASM32_WASIP2_LINKER:-/usr/local/bin/wasm-component-ld}"
linker_version="not needed"
if [[ "$bench" != memory_pressure && -z "${WASMCLOUD_BENCH_FIXED_FIXTURES:-}" ]] && ! linker_version=$("$CARGO_TARGET_WASM32_WASIP2_LINKER" --version); then
  echo "cannot run the fixture linker at ${CARGO_TARGET_WASM32_WASIP2_LINKER}; run ansible-playbook provision.yml --tags wasm-component-ld" >&2
  exit 1
fi

: "${CARGO_TARGET_DIR:=/var/lib/bench/target}"
mkdir -p "$CARGO_TARGET_DIR"

# CPU index reserved by isolcpus= in hetzner-postinstall.sh. Must match.
# Override with WASMCLOUD_BENCH_ISOLATED_CPU= for hosts staged differently.
isolated_cpu="${WASMCLOUD_BENCH_ISOLATED_CPU:-5}"

# Marker for this run; `bench-tools jsonl` uses it as the `find -newer`
# reference so stale data from prior runs of other benches isn't picked up.
marker="${CARGO_TARGET_DIR}/.bench-start-${bench}"

log="${CARGO_TARGET_DIR}/run-${bench}-${GITHUB_RUN_ID:-local}.log"
{
  echo "=== run-bench: ${bench} ==="
  echo "host:   $(hostname)"
  echo "kernel: $(uname -srm)"
  echo "cpu:    $(awk -F: '/^model name/{print $2; exit}' /proc/cpuinfo | sed 's/^ //')"
  echo "online: $(nproc) cpu(s)"
  echo "git:    $(git rev-parse HEAD)"
  # Match what bench-tools/meta.rs records (WASMCLOUD_BENCH_REF), not the
  # dispatch ref, so this log header agrees with the emitted data rows.
  echo "ref:    ${WASMCLOUD_BENCH_REF:-${GITHUB_REF_NAME:-?}}"
  echo "ts:     $(date -u +%FT%TZ)"
  echo "linker: ${linker_version} (${CARGO_TARGET_WASM32_WASIP2_LINKER})"
  rustc --version --verbose
  echo
} | tee "$log"

# Wipe per-bench measurement dirs before the run. Stale data here would
# otherwise leak across benches because the dir at $CARGO_TARGET_DIR is
# persistent (kept for the *build* cache, not the measurement output).
# The build cache lives elsewhere in $CARGO_TARGET_DIR and is preserved.
# Both criterion and gungraun keep "previous run" baseline data we don't use.
rm -rf "${CARGO_TARGET_DIR}/criterion" "${CARGO_TARGET_DIR}/gungraun" "${CARGO_TARGET_DIR}/density" "${CARGO_TARGET_DIR}/pressure"

# Touch the run marker right before invoking cargo so `find -newer "$marker"`
# in `bench-tools jsonl` picks up exactly the files this run produced.
# Belt-and-suspenders with the wipe above: if the wipe is skipped (e.g.,
# manual partial run), the marker still bounds what gets emitted.
touch "$marker"

# Build the wasm fixtures the benches `include_bytes!`. Guarded on the
# xtask dir because compare-bench.sh checks out arbitrary refs: refs that
# predate the xtask crate build their fixtures during `cargo bench`
# themselves, so the explicit step is skipped for them.
if [ -n "${WASMCLOUD_BENCH_FIXED_FIXTURES:-}" ]; then
  mkdir -p crates/wash-runtime/tests/wasm
  for fixture in http_handler_p2 http_handler_p3 svc_http_proxy http_sleeper; do
    cp "${WASMCLOUD_BENCH_FIXED_FIXTURES}/${fixture}.wasm" "crates/wash-runtime/tests/wasm/${fixture}.wasm"
    sha256sum "crates/wash-runtime/tests/wasm/${fixture}.wasm" | tee -a "$log"
  done
elif [[ "$bench" != memory_pressure ]] && [ -d xtask ]; then
  echo "building wasm test fixtures via xtask" | tee -a "$log"
  cargo xtask build-fixtures 2>&1 | tee -a "$log"
fi

# gungraun refuses to run unless gungraun-runner's version equals the gungraun
# version resolved in Cargo.lock. Prefer the shared /usr/local copy that
# provision.yml installs; when the lockfile has moved past it, install the
# matching runner into a per-version cache and point the bench at it.
if [[ "$bench" == gungraun* ]]; then
  want="$(awk '/^name = "gungraun"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)"
  have="$(gungraun-runner --version 2>/dev/null | awk '{ print $NF }' || true)"
  if [ -n "$want" ] && [ "$have" != "$want" ]; then
    root="${WASMCLOUD_BENCH_TOOLS_DIR:-$HOME/.cache/wasmcloud-bench}/gungraun-runner-${want}"
    if [ ! -x "${root}/bin/gungraun-runner" ]; then
      echo "::warning::gungraun-runner ${have:-missing} != Cargo.lock gungraun ${want}; installing ${want} to ${root}" | tee -a "$log"
      cargo install --locked --quiet gungraun-runner --version "$want" --root "$root" 2>&1 | tee -a "$log"
    fi
    # Read at compile time (option_env!); rustc tracks it, so a change rebuilds the bench.
    export GUNGRAUN_RUNNER="${root}/bin/gungraun-runner"
    echo "using GUNGRAUN_RUNNER=${GUNGRAUN_RUNNER}" | tee -a "$log"
  fi
fi

# gungraun: pin execution to the isolated CPU through Cargo's runner, so
# compilation can use the non-isolated cores. The criterion-style benches are
# multi-threaded (tokio + hyper) and would lose throughput under taskset,
# so they run unpinned across the non-isolated cores.
prefix=()
if [[ "$bench" == gungraun* ]]; then
  if [ -x "$(command -v taskset)" ]; then
    runner_target=$(rustc --print host-tuple | tr '[:lower:]-' '[:upper:]_')
    prefix=(env "CARGO_TARGET_${runner_target}_RUNNER=taskset -c $isolated_cpu")
    echo "pinning $bench execution to CPU $isolated_cpu via Cargo's runner" | tee -a "$log"
  else
    echo "::warning::taskset not installed; running $bench unpinned" | tee -a "$log"
  fi
fi

# Benches that need a non-default feature to compile to anything but a
# stub. Kept here rather than in the workflow so a local `run-bench.sh
# gungraun_plugin` behaves identically to CI.
features=()
case "$bench" in
  scale_density)
    mkdir -p "${CARGO_TARGET_DIR}/density"
    export WASH_SCALE_REPORT_JSON="${CARGO_TARGET_DIR}/density/${bench}.json"
    # The published sweep, unless a preset is named.
    preset=""
    for arg in "${@:2}"; do
      if [[ " $scale_density_presets " == *" $arg "* ]]; then
        preset="$arg"
      fi
    done
    if [ -z "$preset" ]; then
      # Each mode publishes its own series: enforce keeps the default name,
      # growth runs as `<flavour>-growth`.
      export WASH_SCALE_GUEST_MEMORY_MODE="${WASH_SCALE_GUEST_MEMORY_MODE:-enforce,growth}"
      # Both flavours at reduced memory reservations publish their own series,
      # `<flavour>-layout<reservation>+<guard>`, using the first mode.
      export WASH_SCALE_MEMORY_RESERVATION="${WASH_SCALE_MEMORY_RESERVATION:-default,1GiB,256MiB,64MiB}"
    fi
    ;;
  gungraun_plugin)
    features=(--features host-component-plugins)
    echo "enabling features: ${features[*]}" | tee -a "$log"
    ;;
esac

if [[ "$bench" == memory_pressure ]]; then
  cargo run -p bench-tools --quiet -- memory-pressure --target-dir "$CARGO_TARGET_DIR" "${@:2}" 2>&1 \
    | tee -a "$log"
else
  sample_root=""
  if [[ "$bench" == gungraun* ]]; then
    sample_root=$(mktemp -d "${CARGO_TARGET_DIR}/.gungraun-samples.XXXXXX")
    # Retain completed samples for diagnosis if a later process fails.
    trap 'if [ -n "$sample_root" ] && [ -d "$sample_root" ]; then
      rm -rf "${CARGO_TARGET_DIR}/gungraun"
      mv "$sample_root" "${CARGO_TARGET_DIR}/gungraun"
    fi' EXIT
  fi
  for sample in $(seq 1 "$samples"); do
    if [ -n "$sample_root" ]; then
      echo "instruction sample ${sample}/${samples}" | tee -a "$log"
    fi
    "${prefix[@]}" cargo bench -p wash-runtime "${features[@]}" --bench "$bench" -- "${@:2}" 2>&1 \
      | tee -a "$log"
    if [ -n "$sample_root" ]; then
      mv "${CARGO_TARGET_DIR}/gungraun" "${sample_root}/sample-${sample}"
    fi
  done
  if [ -n "$sample_root" ]; then
    mv "$sample_root" "${CARGO_TARGET_DIR}/gungraun"
    sample_root=""
  fi
fi

# The hashes logged above describe the measured guests only if nothing in
# `cargo bench` (such as an older build.rs) rebuilt them in place.
if [ -n "${WASMCLOUD_BENCH_FIXED_FIXTURES:-}" ]; then
  for fixture in http_handler_p2 http_handler_p3 svc_http_proxy http_sleeper; do
    if ! cmp -s "${WASMCLOUD_BENCH_FIXED_FIXTURES}/${fixture}.wasm" "crates/wash-runtime/tests/wasm/${fixture}.wasm"; then
      echo "::error::${fixture}.wasm changed during cargo bench; this ref rebuilt the shared guest" | tee -a "$log"
      exit 1
    fi
  done
fi

echo "WASMCLOUD_BENCH_LOG=${log}" >> "${GITHUB_OUTPUT:-/dev/null}"
echo "WASMCLOUD_BENCH_MARKER=${marker}" >> "${GITHUB_OUTPUT:-/dev/null}"
echo "log: $log"
