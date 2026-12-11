# wasmCloud bench runner

Operator's runbook for the dedicated `wash-runtime` benchmark host
(`<WASMCLOUD_BENCH_HOSTNAME>`) and the GitHub-driven pipeline that runs against
it. Read top-to-bottom for a fresh setup; jump to a section for an
existing host.

> **TL;DR.** A single Hetzner box, locked-down kernel/cpufreq settings
> for reproducibility, a self-hosted GitHub Actions runner that fires
> on `workflow_dispatch`, S3 for artifacts, CloudFront in front for
> public reads, and [https://wasmcloud.github.io/arewefastyet](https://https://wasmcloud.github.io/arewefastyet)
> as the trend dashboard (separate repo:
> [`wasmCloud/arewefastyet`](https://github.com/wasmCloud/arewefastyet)).

## Contents

1. [Hardware](#1-hardware)
2. [SSH access](#2-ssh-access)
3. [OS install (Hetzner rescue → Ubuntu)](#3-os-install-hetzner-rescue--ubuntu)
4. [Bench-time kernel/cpufreq tweaks](#4-bench-time-kernelcpufreq-tweaks)
5. [Toolchain + dependencies](#5-toolchain--dependencies)
6. [Self-hosted GitHub Actions runner](#6-self-hosted-github-actions-runner)
7. [Pipeline architecture](#7-pipeline-architecture)
8. [AWS bootstrap (S3 + CloudFront + IAM)](#8-aws-bootstrap-s3--cloudfront--iam)
9. [Running a bench](#9-running-a-bench)
10. [Pre-flight assertions](#10-pre-flight-assertions)
11. [What gets stored where](#11-what-gets-stored-where)
12. [Re-staging from scratch](#12-re-staging-from-scratch)
13. [Troubleshooting](#13-troubleshooting)
14. [Files in this directory](#14-files-in-this-directory)
15. [Dependency cadence](#15-dependency-cadence)
16. [Out of scope](#16-out-of-scope)

---

## 1. Hardware

Single dedicated Hetzner host. Live detail on the box via `lscpu`, `lsblk`,
`free -h`, `uname -srm`; summary:

|                      |                                                                                    |
| -------------------- | ---------------------------------------------------------------------------------- |
| **Provider**         | Hetzner                                                                            |
| **CPU**              | AMD Ryzen 5 3600 (6 cores / 12 threads, Zen 2, AVX2 + AES-NI + SHA-NI; no AVX-512) |
| **Base / max clock** | ~3.6 GHz / 4.208 GHz                                                               |
| **RAM**              | 62 GiB DDR4, no swap                                                               |
| **Storage**          | 2× Samsung MZVL2512HCJQ NVMe, 476.94 GiB each (RAID1 via mdadm)                    |
| **NIC**              | 1× 1 GbE                                                                           |
| **Boot mode**        | Legacy BIOS                                                                        |
| **OS**               | Ubuntu 24.04 LTS (Noble) amd64                                                     |
| **Hostname**         | `<WASMCLOUD_BENCH_HOSTNAME>` (operator runbook — 1Password)                        |
| **IPv4**             | `<WASMCLOUD_BENCH_HOST_IP>` (operator runbook — 1Password)                         |
| **IPv6**             | `<WASMCLOUD_BENCH_HOST_IPV6>` (operator runbook — 1Password)                       |

The box is dedicated to benchmarking — nothing else runs on it. Don't
co-locate workloads if numbers are to mean anything across runs.

## 2. SSH access

The deploy keypair is `~/.ssh/hetzner_bench` (operator's laptop).

```sh
ssh -i ~/.ssh/hetzner_bench root@<WASMCLOUD_BENCH_HOST_IP>
```

Optional `~/.ssh/config` entry for convenience:

```text
Host wasmcloud-bench
    HostName <WASMCLOUD_BENCH_HOST_IP>
    User root
    IdentityFile ~/.ssh/hetzner_bench
    IdentitiesOnly yes
```

**Authentication policy:**

- Key-only. `PasswordAuthentication no`, `PermitRootLogin prohibit-password`,
  set via the drop-in `/etc/ssh/sshd_config.d/00-bench-host-hardening.conf`.
- The deploy public key is carried into the installed OS automatically
  (`installimage`'s `-t yes` "take over rescue keys" path).
- Host key fingerprints are pinned in `~/.ssh/known_hosts` after install.
  When re-staging, refresh them; `installimage` regenerates host keys.

### 2.1 Work that outlives the SSH session

When an SSH session closes, systemd-logind kills every process the session
started, root's included. `provision.yml --tags logind` sets this with the
drop-in `/etc/systemd/logind.conf.d/50-bench.conf` (`KillUserProcesses=yes`,
and an empty `KillExcludeUsers=` because the default exempts root). The same
tag sets `ClientAliveInterval 30` / `ClientAliveCountMax 4` in
`/etc/ssh/sshd_config.d/50-bench-keepalive.conf`, so a connection that drops
without closing (laptop sleep, network loss) ends its session within about two
minutes instead of the ~2 h TCP keepalive takes.

Without it, a dropped connection leaves its work running. A root `bash -s`
polling `docker ps` once ran for 43 hours this way. It barely registered in
the load average, but it kept the socket-activated Docker daemon up, so the
pre-flight refused every criterion and gungraun bench (§10, pre-flight
assertions).

The trade-off: `nohup`, `&`, `disown`, `tmux` and `screen` no longer keep work
alive after you disconnect. Run work meant to outlive the session as its own
transient unit:

```sh
systemd-run --unit=<name> --working-directory=/opt/wasmcloud \
  bash -c '. /root/.cargo/env && cargo bench -p wash-runtime --bench http_invoke'
journalctl -u <name> -f        # its output
systemctl stop <name>          # stop it early
```

Stop the unit when you're done with it; the pre-flight doesn't look at
`systemd-run` units, only at login sessions.

## 3. OS install (Hetzner rescue → Ubuntu)

Hetzner ships every dedicated server with a Rescue System (PXE-booted
Debian) that exposes the raw disks. Our OS install runs from there.

The local script [`stage-hetzner.sh`](./stage-hetzner.sh) orchestrates:

```sh
./scripts/bench/stage-hetzner.sh
```

It:

1. Asserts `hostname == rescue` over SSH.
2. Copies [`hetzner-autosetup.cfg`](./hetzner-autosetup.cfg) and
   [`hetzner-postinstall.sh`](./hetzner-postinstall.sh) to the rescue.
3. Prompts for the literal string `WIPE` (the install destroys both disks).
4. Runs Hetzner's `installimage` in batch mode:
   ```sh
   /root/.oldroot/nfs/install/installimage -a -c /autosetup -x /tmp/postinstall.sh
   ```
5. Reboots into the freshly-installed system.

**Autosetup config** ([`hetzner-autosetup.cfg`](./hetzner-autosetup.cfg)):

```text
DRIVE1     /dev/nvme0n1
DRIVE2     /dev/nvme1n1
SWRAID     1
SWRAIDLEVEL 1
BOOTLOADER grub
HOSTNAME   <WASMCLOUD_BENCH_HOSTNAME>
PART       /boot ext4 1024M
PART       /     ext4 all
IMAGE      /root/.oldroot/nfs/install/../images/Ubuntu-2404-noble-amd64-base.tar.gz
```

Layout deliberately:

- **mdraid RAID1** mirrors both NVMes — disk loss should not lose bench
  data while a run is in flight (every result also lands in S3).
- **No swap** — eliminates a known source of runtime jitter.

After install, host-key fingerprints change (`installimage` regenerates
them). Refresh:

```bash
ssh-keygen -R <WASMCLOUD_BENCH_HOST_IP>
ssh-keyscan -t rsa,ecdsa,ed25519 <WASMCLOUD_BENCH_HOST_IP> >> ~/.ssh/known_hosts
```

## 4. Bench-time kernel/cpufreq tweaks

Applied in the install chroot by [`hetzner-postinstall.sh`](./hetzner-postinstall.sh)
so they survive every reboot. Three tweaks, with the rationale:

### 4.1 `nosmt` on the kernel cmdline

Disables hyper-threading. The host comes online with **6 physical
cores** instead of 12 logical CPUs.

**Why:** SMT-pair scheduling jitter is one of the largest sources of
variance in latency benches. Two threads sharing a core's L1/μop cache
will see each other's cache pressure depending on what else the kernel
schedules on the sibling, which drives p99 spikes. With SMT off,
each criterion iteration runs on a fully-owned core and per-iteration
variance drops markedly (we observed std-dev for `hot_invocation` go
from ~14 µs to ~500 ns after this single change).

**How it's wired:** Hetzner's `/etc/default/grub.d/hetzner.cfg`
unconditionally rewrites `GRUB_CMDLINE_LINUX_DEFAULT="consoleblank=0"`,
which would clobber a direct edit to `/etc/default/grub`. So we drop a
`zz-bench.cfg` that sorts after Hetzner's file and *appends* `nosmt`:

```sh
GRUB_CMDLINE_LINUX_DEFAULT="${GRUB_CMDLINE_LINUX_DEFAULT} nosmt"
```

Verify with `nproc` (expect `6`) and `grep nosmt /proc/cmdline`.

### 4.2 `isolcpus=5 nohz_full=5 rcu_nocbs=5` on the kernel cmdline

Reserves CPU 5 from the general scheduler. Pair with `taskset -c 5` to
pin a bench process to it.

**Why:** even with `nosmt` and the performance governor, the kernel can
still preempt a bench thread for IRQ handling, RCU callbacks, or the
periodic scheduler tick. For `gungraun`, pinning reduces interference and measurement runtime.
Valgrind counts executed instructions precisely, but async scheduling and background work
can still change which instructions execute. For wall-clock benches that we may pin
later, scheduler interference is a direct source of p99 variance.

The three flags together give us:

- `isolcpus=5` removes CPU 5 from the general SMP load-balancer. Nothing
  is scheduled there unless explicitly asked.
- `nohz_full=5` stops the periodic scheduler tick on CPU 5 when only
  one runnable task is on it. Kills timer-driven jitter.
- `rcu_nocbs=5` offloads RCU callbacks off CPU 5 to a kthread on the
  housekeeping cores.

CPU index `5` is the last with `nosmt` (CPUs 0..5). Reserving the
trailing CPU leaves 5 cores for the runner agent + system, which is
plenty.

**How it's used:** [`run-bench.sh`](./run-bench.sh) uses Cargo's target runner
to wrap `gungraun` execution in `taskset -c 5`.
Compilation stays on the non-isolated cores.
The criterion benches are multi-threaded and would lose throughput under pinning,
so they run unpinned across CPUs 0–4.
Override the CPU index via `WASMCLOUD_BENCH_ISOLATED_CPU=`
if the host was staged with a different reservation.

**How it's wired:** the same `zz-bench.cfg` GRUB drop-in that appends
`nosmt` also appends the three isolation flags.

Verify:

```sh
cat /sys/devices/system/cpu/isolated      # → 5
cat /proc/cmdline | tr ' ' '\n' | grep -E '^(isolcpus|nohz_full|rcu_nocbs)='
```

**Rollout to an already-staged host:** if `hetzner-postinstall.sh` was
updated after the box was last staged, the drop-in isn't there yet. Run
the Ansible playbook with the `kernel` tag to apply just the GRUB
drop-in idempotently:

```sh
cd scripts/bench/ansible
ansible-playbook provision.yml --tags kernel
ssh -i ~/.ssh/hetzner_bench root@"$WASMCLOUD_BENCH_HOST_IP" reboot
```

The playbook writes the same content `hetzner-postinstall.sh` would
have produced at install time, so the live-patched box and a
fresh-installed box converge on identical state.

### 4.3 cpufreq governor pinned to `performance`

Pins every online CPU's `scaling_governor` to `performance` on boot,
disabling Intel/AMD pstate's "ondemand"-style frequency scaling.

**Why:** `ondemand` ramps clocks based on load, which means a bench
warm-up doesn't actually run at the steady-state frequency the
measured iterations will. Worse, AMD's CPB (Core Performance Boost)
dynamically changes which cores can boost based on thermal headroom,
so different cores hit different peak frequencies. Pinning to
`performance` parks every core at its rated max so warm-up and
measurement are at the same clock.

**How it's wired:** a oneshot systemd unit
`/etc/systemd/system/cpu-performance.service` that runs at boot and
echoes `performance` into every `scaling_governor` sysfs node.

Verify with:
```sh
cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor    # → performance
systemctl is-active cpu-performance.service                  # → active
```

### 4.4 No swap

Set in the partition layout (no `PART swap …` line). Avoids OOM-driven
swap-in stalls during bench runs. 62 GiB RAM is plenty for criterion
to run without ever pressuring memory.

### 4.5 What we explicitly do **not** tune

- **NUMA pinning** — single-socket Ryzen, irrelevant.
- **Transparent huge pages, swappiness, dirty ratios** — left at
  Ubuntu defaults. Add deliberately if bench numbers ever justify.
- **CPU C-states** — left at hardware defaults; the `performance`
  governor already pins clocks. Disabling C-states improves p99 at a
  big idle-power cost; not warranted yet.

Document any future tweak in this section AND bake it into the
post-install script (chroot, fresh install) plus the Ansible playbook
(running host) so the next re-stage *and* the next live patch get it
for free.

## 5. Toolchain + dependencies

Run after the OS is up, from your laptop. Provisioning lives in an
Ansible playbook at [`scripts/bench/ansible/`](./ansible/). It's
idempotent — re-run any time to apply drift (new apt deps, a pinned
version bump, a kernel-cmdline change, etc.).

**Prereqs on the laptop:**

```sh
brew install ansible                  # or `pipx install ansible`, your call
brew install --cask 1password-cli     # for the env-helper below

# Populate the env vars from 1Password (item: WASMCLOUD_BENCH_BOX).
# Source, don't execute — the script exports into your current shell.
source scripts/bench/op-env.sh

# SSH_KEY defaults to ~/.ssh/hetzner_bench; override if it lives elsewhere.
```

The helper expects an item called `WASMCLOUD_BENCH_BOX` with fields
`WASMCLOUD_BENCH_HOST_IP`, `WASMCLOUD_BENCH_HOSTNAME`, and (optionally) `WASMCLOUD_BENCH_HOST_IPV6`.
Override the item name with `WASMCLOUD_BENCH_OP_ITEM=<name>` if yours
lives under a different label.

**Run the playbook:**

```sh
cd scripts/bench/ansible
ansible-playbook provision.yml                  # everything
ansible-playbook provision.yml --tags toolchain # apt + rustup + gungraun only
ansible-playbook provision.yml --tags kernel    # just GRUB drop-in
ansible-playbook provision.yml --tags logind    # kill a closed SSH session's work (§2.1)
ansible-playbook provision.yml --check          # dry-run; no changes
```

The playbook installs (as `root` on the bench host):

- **apt:** `build-essential pkg-config libssl-dev clang cmake git curl jq
  ca-certificates valgrind`
  - `valgrind` is the measurement engine for the `gungraun`
    instruction-count bench (see §9 and the `gungraun-runner`
    bullet below).
- **rustup** as `root`, with `stable` as the default toolchain. Inside
  the wasmCloud workspace the repo's `rust-toolchain.toml` takes
  precedence (also `stable`, with the `wasm32-unknown-unknown`,
  `wasm32-wasip1`, and `wasm32-wasip2` targets). The default is set so
  out-of-tree `cargo install` invocations (notably
  `gungraun-runner` below) have something to pick.
- **`gungraun-runner`** via `cargo install --version <X>`, where `<X>`
  is the `gungraun` version resolved in `Cargo.lock`. gungraun (formerly
  `iai-callgrind`; renamed at 0.17.0) enforces equality between the
  runner binary and the crate. When the lockfile moves ahead of this
  copy (e.g. a Dependabot bump), `run-bench.sh` installs the matching
  runner under `~/.cache/wasmcloud-bench/` and sets `GUNGRAUN_RUNNER`,
  so the bench keeps working until the next Ansible run.
- **`wasm-component-ld`** in `/usr/local/bin`, pinned by `provision.yml`.
  `run-bench.sh` selects this binary with
  `CARGO_TARGET_WASM32_WASIP2_LINKER` and logs its version before building.
  This also covers existing runners whose Cargo config predates the linker
  setup. An explicit `CARGO_TARGET_WASM32_WASIP2_LINKER` is preserved. To
  install or repair the shared binary, run
  `ansible-playbook provision.yml --tags wasm-component-ld`.
- **Node.js (current LTS)** from NodeSource's apt repo. The CI
  workflow runs `.github/scripts/*.mjs` via `run: node …`, which
  needs an OS-level `node` on `PATH` (self-hosted runners do not
  expose the actions-runner agent's bundled Node to `run:` steps).
  The Ubuntu apt `nodejs` package is on Node 18, which is past EOL,
  so we install via NodeSource and pin the major version in
  `provision.yml` (`node_lts_major`).
- **Repo clone** at `/opt/wasmcloud` (used for ad-hoc/manual benches;
  the CI runner uses its own workspace, see §6).
- A **smoke build**:
  ```sh
  cargo xtask build-fixtures   # benches include_bytes! the wasm fixtures
  cargo bench -p wash-runtime --bench http_invoke --no-run
  ```
  to verify the bench binary compiles end-to-end. ~3 minutes cold.
  (`run-bench.sh` runs `cargo xtask build-fixtures` for you; it's only
  needed by hand for manual `cargo bench` invocations like this one.)

Verify after the script:

```sh
nproc                              # 6
uname -r                           # 6.8.0-* (Ubuntu Noble)
cargo --version                    # rustup-pinned stable
valgrind --version                 # valgrind-3.22.x or newer
gungraun-runner --version          # the gungraun version in Cargo.lock
node --version                     # the node_lts_major pinned in provision.yml
cat /etc/wasmcloud-bench-stage     # post-install marker
```

## 6. Self-hosted GitHub Actions runner

The CI pipeline runs on a self-hosted runner registered to
`wasmCloud/wasmCloud` with the labels `self-hosted, bench, hetzner`
(short-lived hosts use another label; see §6.2).

Setup is a one-shot. The 1-hour expiry only governs the window between
"obtain a registration token" and "`config.sh` consumes it". Once
`config.sh` finishes, GitHub exchanges that token for long-lived,
auto-rotating runner credentials in `/opt/actions-runner/.credentials`,
and the runner never needs a registration token again unless it's
deregistered or the host is re-staged. See §6.1.

1. Generate a registration token. Either:

   - **GitHub UI:** Settings → Actions → Runners → New self-hosted runner.
   - **gh CLI** (operator-side; see §6.1 below).

2. From your laptop, push it to the host (token via env, not CLI flag,
   so it never lands in `/proc/<pid>/cmdline`):

   ```sh
   ssh -i ~/.ssh/hetzner_bench root@<WASMCLOUD_BENCH_HOST_IP> \
     'cd /opt/wasmcloud && \
      sudo WASMCLOUD_BENCH_RUNNER_TOKEN=<TOKEN> bash scripts/bench/install-runner.sh'
   ```

[`install-runner.sh`](./install-runner.sh) is idempotent (bails if
`/opt/actions-runner` already exists; remove it manually to re-register
with a fresh token). It:

- Creates a non-root **`bench`** user (no shell login). The runner
  process runs as `bench` via systemd.
- Installs **AWS CLI v2** (from the official zip — apt's `awscli`
  package is v1) and `zstd`.
- Installs **rustup as the `bench` user** so `cargo` is available in
  the workflow's PATH. The actual toolchain is auto-installed on
  first build via `rust-toolchain.toml`.
- Downloads `actions-runner-linux-<x64|arm64>-2.337.0.tar.gz`, **verifies the
  SHA256** (constant in the script — bump version + sha together
  when upgrading), extracts to `/opt/actions-runner`.
- Registers the runner with labels `self-hosted, bench, hetzner` and
  name `<WASMCLOUD_BENCH_HOSTNAME>`.
- Installs the runner as a systemd service (`./svc.sh install bench`)
  that starts on boot.

**Persistent paths (owned by `bench`):**

| Path                    | Purpose                                                                                                                                                  |
| ----------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/var/lib/bench`        | `bench` user's home (where rustup installs cargo)                                                                                                        |
| `/var/lib/bench/work`   | `_work` dir GitHub uses for workflow runs                                                                                                                |
| `/var/lib/bench/target` | `$CARGO_TARGET_DIR` set in the workflow — kept outside the workspace so `actions/checkout`'s `clean` step doesn't blow away the cargo cache between runs |
| `/opt/actions-runner`   | runner binary + config                                                                                                                                   |

**Runner upgrade procedure:**

1. Bump `RUNNER_VERSION`, `RUNNER_SHA256_X64` and `RUNNER_SHA256_ARM64` in
   [`install-runner.sh`](./install-runner.sh) (SHA256 from the runner
   release page).
2. On the host, stop the service, run `./config.sh remove --token …`
   (use a fresh removal token from GitHub), `rm -rf /opt/actions-runner`.
3. Re-run `install-runner.sh` with a fresh registration token.

### 6.1 Token generation via gh CLI (operator-triggered)

Instead of clicking through the GitHub UI, an operator with admin on
`wasmCloud/wasmCloud` can mint a fresh registration token from a local
shell. This is a write API call (it creates a credential), so it's an
**operator-side, manually-invoked** action — Claude/automation does not
run this.

```sh
TOKEN=$(gh api -X POST \
  /repos/wasmCloud/wasmCloud/actions/runners/registration-token \
  --jq '.token')

ssh -i ~/.ssh/hetzner_bench root@<WASMCLOUD_BENCH_HOST_IP> \
  "WASMCLOUD_BENCH_RUNNER_TOKEN=$TOKEN bash -s" \
  < scripts/bench/install-runner.sh
```

Requirements on the operator's laptop:

- `gh` authenticated as a user with admin on the repo, **or** a
  fine-grained PAT / GitHub App credential with `Administration: write`.
- `WASMCLOUD_BENCH_HOSTNAME` and `<WASMCLOUD_BENCH_HOST_IP>` exported from 1Password
  (item: *wasmCloud Bench Host (Hetzner)*).

The token is single-use and short-lived (~1 hour). It flows: gh API →
local shell variable → SSH env → `config.sh` on the host. It never
touches the repo, a CI log, or `/proc/<pid>/cmdline` (env-only).

### 6.2 Short-lived bench hosts

A bench host other than the dedicated one is brought up for a run and torn
down after it. Each one gets a **host label**, its runner label: lowercase
words joined by `-`, such as `aws-c7i-metal`
([`bench-host.mjs`](../../.github/scripts/bench-host.mjs)). To add one:

1. Provision it like the dedicated host (§4, §5): `nosmt`, one isolated CPU,
   the `performance` governor, and `provision.yml`.
2. Register its runner with the label and, when they differ from the dedicated
   host's 6 and 5, its online CPU count and isolated CPU:

   ```sh
   sudo WASMCLOUD_BENCH_RUNNER_TOKEN=<TOKEN> bash scripts/bench/install-runner.sh \
     --label aws-c7i-metal --nproc 8 --isolated-cpu 7
   ```

   `--nproc` and `--isolated-cpu` go into the runner's `.env` as
   `WASMCLOUD_BENCH_EXPECTED_NPROC` and `WASMCLOUD_BENCH_ISOLATED_CPU`.
3. Set the repo variable the script prints,
   `WASMCLOUD_BENCH_<LABEL>_HOSTNAME` (`-` becomes `_`), to the host's
   hostname.
4. Dispatch `bench`, `k6bench` or `bench-compare` with `host: <label>`.
   Release runs always use `hetzner`.

Every row records its `host_label`, and `history.json` keeps each label's
rows apart (§11). Every host's rows are published; arewefastyet charts one
host at a time (`?host=<label>`), with `hetzner` as the default.

To tear one down, deregister its runner (`./config.sh remove`) before
deleting the host. The repo variable can stay for the next time.

**EC2 and arm64 hosts.** A cloud VM differs from the dedicated host in a few
ways the scripts handle with flags rather than edits:

- **No cpufreq driver.** EC2 VMs (Graviton included) expose no
  `cpufreq/` in sysfs; the hypervisor sets the clock. Register the runner with
  `--no-cpufreq` so the pre-flight skips the governor check. It still fails if
  a driver appears later.
- **No SMT on Graviton.** `nosmt` is a no-op, so `--nproc` is the vCPU count.
  Isolate the last CPU (`-e isolated_cpu=<n-1>` for `provision.yml`,
  `--isolated-cpu <n-1>` for `install-runner.sh`).
- **arm64.** `install-runner.sh` picks the runner tarball for `uname -m`.
  `provision.yml` skips the k6bench binaries off x86_64 (they're pinned to
  amd64); run it with `--skip-tags k6bench`.
- **Login.** EC2 images log in as `ubuntu` with sudo, not `root`. Point
  Ansible at the host with a local inventory that sets `ansible_user: ubuntu`
  and `ansible_become: true`, plus a `ProxyJump` in `~/.ssh/config` when the
  host is reachable only through a jump box.

For a 64-vCPU c9g.16xlarge, for example:

```sh
WASMCLOUD_BENCH_HOSTNAME=<hostname> ansible-playbook -i <inventory> provision.yml \
  --skip-tags k6bench -e isolated_cpu=63 -e vm_max_map_count=16777216
sudo WASMCLOUD_BENCH_RUNNER_TOKEN=<TOKEN> bash scripts/bench/install-runner.sh \
  --label aws-c9g-16xlarge --nproc 64 --isolated-cpu 63 --no-cpufreq
```

The c9g also carries `-e vm_max_map_count=16777216` for the `million_warm`
preset (`bench.yml`), whose 1.6M-memory pool needs about 10M mappings;
`provision.yml` leaves `vm.max_map_count` alone unless it is given.

### 6.3 Sharing a box with other runners

A box can run another repository's bench runner beside this one. The
aws-c9g-16xlarge box also runs Cosmonic Control's agent density bench, as
the `cbench` user. Every measuring step takes `/var/lock/bench-box.lock`
through
[`.github/scripts/bench-box-lock.sh`](../../.github/scripts/bench-box-lock.sh),
and Control's run script takes the same lock, so two benches never share the
machine. The pre-flight host checks run inside the same lock, since another
bench's load would fail their load check. A job waits for the lock rather
than failing, but the wait counts toward the job's `timeout-minutes`. Since
`/var/lock` is a tmpfs, the script makes the file again after a reboot.
The workflows run the script from their own commit's tools checkout, like
the pre-flight, so a benched ref from before the lock existed still takes
it.

## 7. Pipeline architecture

```text
workflow_dispatch / release
           │
           ▼
self-hosted bench runner
  checkout + preflight → run → summary → data artifact
           │
           ▼
GitHub-hosted publisher
  download artifact → AWS OIDC → S3 upload + history merge → CloudFront invalidation
                                │
                                ▼
                    arewefastyet reads history.json
```

**Workflows:** [`bench.yml`](../../.github/workflows/bench.yml) dispatches
each matrix entry through [`bench-run.yml`](../../.github/workflows/bench-run.yml).

- Trigger: `workflow_dispatch` and published releases. Inputs:
  - `bench`: a bench or named variant from the workflow's choices.
  - `ref`: any branch/tag/sha or `#PR`; defaults to the workflow's ref.
  - `args`: extra `bench-tools memory-pressure` flags for `memory_pressure`,
    or a preset that `BENCH_VARIANTS` names for `scale_density` (`max-scale`).
    Other benches refuse a non-empty value.
- Published releases run `http_invoke`, `service_http`, `gungraun`, and
  `max_scale`. These run after publication, not as a pre-release gate.
- Variants: a `bench` choice may name an entry in `BENCH_VARIANTS` (in
  `bench.yml`) instead of a bench. It runs that entry's `bench` with either
  its `args`, the name of a preset the bench defines and versions with its
  code, or its `env`, variables the bench reads from its environment.
  Dispatching the bench with a variant's preset as `args` runs that variant.
  Variants can run manually or in the release subset. Their results remain
  in the workflow summary and artifact, and stay out of the public benchmark
  history unless the entry names a `publish_group`. A density variant with
  one publishes under that group instead of `density`
  (`bench-tools jsonl --group`, or `WASMCLOUD_BENCH_GROUP`), so its rows form
  their own series, each flavour with a per-step `ramp` row; the publisher
  refuses a row in any other group and keeps the run's files under
  `<bench>/<group>/` in S3. An entry with a `publish_host` publishes only from
  that host, and an entry never publishes from a ref whose `bench-tools`
  predates `jsonl --group`; the matrix job warns and runs it unpublished.
  - `million_warm`: an `env` preset, published as `density-max` from
    `aws-c9g-16xlarge` only, the record run the density page on arewefastyet
    draws.
  - `max_scale`: `scale_density -- max-scale`, which sets
    `WASH_SCALE_MEMORY_RESERVATION=256MiB`, `WASH_SCALE_MEMORY_GUARD=64KiB`,
    `WASH_SCALE_GUEST_MEMORY_MODE=growth` and `WASH_SCALE_MEMORY_LIMIT=2GiB`
    (`crates/wash-runtime/benches/scale_density.rs`). Run it locally with
    `cargo bench -p wash-runtime --bench scale_density -- max-scale`, or
    `scripts/bench/run-bench.sh scale_density max-scale`.
    It produces only `warm-growth-layout256MiB+64KiB` and
    `scale-to-zero-growth-layout256MiB+64KiB`, with no default-layout runs.
    The terminal readout and workflow summary show `max-process-memory`
    for each run; the summary heading also includes that limit in GiB.
    The reduced layout moves an isolation boundary (`THREAT_MODEL.md`), so
    it runs only when named and is never part of the default sweep.
  - `max_scale` results are published as group `density-max-scale`:
    - Its rows form their own series, apart from the default sweep's
      `density` rows and `million_warm`'s `density-max`.
    - It cannot run under a different configuration. The preset refuses
      its own variables when they are also set in the environment, so every
      row under its labels measured the same layout, mode and 2 GiB limit.
      Its variant sets no `env`.
    - An older ref fails instead of running something else. A bench that
      predates a preset rejects its name as a flavour filter it cannot
      match, and `bench-run.yml` refuses to run a ref whose `run-bench.sh`
      would drop the argument: it asks `run-bench.sh --takes-args <bench>`,
      which an older script fails.
- The single `[self-hosted, bench, hetzner]` runner serializes measurements
  (a dispatch's `host` input picks another; §6.2).
  Each entry measures the commit resolved before queuing and publishes as soon
  as its own measurement completes.
- The bench job has `contents: read`. Only the GitHub-hosted publisher has
  `id-token: write` for AWS OIDC.
- `CARGO_TARGET_DIR=/var/lib/bench/target` so the cache survives
  `actions/checkout`'s clean.
- `persist-credentials: false` on checkout — the runner runs untrusted
  user code (the bench under test) and we don't want it to read the
  GITHUB_TOKEN.

**Steps, in order:**

1. **Pre-flight** ([`bench-preflight.mjs`](../../.github/scripts/bench-preflight.mjs)) — see §10.
2. **Run bench** ([`run-bench.sh`](./run-bench.sh)) — sources cargo,
   runs `cargo bench -p wash-runtime --bench <name> -- <args>`,
   tees output to a per-run log under `$CARGO_TARGET_DIR`.
3. **Summary** (`cargo run -p bench-tools -- summary --bench <name>`) —
   emits a markdown table to `$GITHUB_STEP_SUMMARY` with one row per
   `(group, param)`. Unit semantics live in
   [`crates/bench-tools/src/markdown.rs`](../../crates/bench-tools/src/markdown.rs):
   RPS for batch-throughput benches, B/s for byte throughput, time
   otherwise. For `gungraun` the same subcommand emits an
   instruction-count table from the gungraun output instead.
4. **Upload artifact** — the criterion and/or gungraun output dirs as
   `bench-<bench>-<run-id>` with 90-day retention.
5. **Prepare publish artifact** —
   [`bench-push-results.mjs`](../../.github/scripts/bench-push-results.mjs)
   archives the data and generates JSONL and metadata without AWS credentials.
   The host log is removed after the required uploads. Failed runs keep their
   output in the job log.
6. **Publish from a GitHub-hosted job** — downloads that data artifact, assumes
   `WASMCLOUD_BENCH_AWS_ROLE_ARN` through OIDC, uploads under `runs/…`,
   merges `history.json`, and invalidates CloudFront. The publisher checks
   every row against the resolved commit, ref, bench, run ID, and attempt.

**Triggers:** `workflow_dispatch` plus `release: published` (the latter
auto-populates the releases timeline; see §9.3). GitHub requires repo write
access for manual dispatch, but that includes non-maintainers with write
access. The `release` matrix is intentionally narrower than the dispatch
choice list — see §9.3.

**Sibling pipeline:** [`k6bench.yml`](../../.github/workflows/k6bench.yml)
runs the system-level k6 load tests in [`../k6bench/`](../k6bench/README.md)
on this same runner, with the same triggers, and publishes to the same bucket
and `history.json` through a separate GitHub-hosted job. It has no workflow
concurrency group; the single bench runner serializes measurements. Publishers
use conditional S3 writes so overlapping bench and k6 runs cannot lose rows.

**GPU pipeline:** [`gpubench.yml`](../../.github/workflows/gpubench.yml) runs
the benched ref's `scripts/gpubench/run.sh` on other self-hosted boxes,
`[self-hosted, gpubench, <kind>-<class>]` (e.g. `cuda-l4`), never on this host,
and publishes through the same GitHub-hosted publisher with the box label as
the rows' `host_label`. Smoke runs are never published. A pull-request ref is
published only with `publish_pr`, and its rows keep the `pull/N` ref, so they
stay out of the GPU view's `main` history. The workflow, matrix and publisher
always come from the dispatch ref, so a PR can be benched and published from
`main` without its own copy of them.

**Why no `pull_request_target` trigger:** see §9.4. Self-hosted runners
on a public repo are a foot-gun if exposed to fork PRs (a fork can
ship a malicious workflow file or build script to your bench host).
Comparison runs use `workflow_dispatch` only.

### Restrict bench dispatch to maintainers

Apply a repository Actions policy for `bench.yml`, `bench-run.yml`,
`bench-compare.yml`, `k6bench.yml`, `k6bench-run.yml`, `gpubench.yml`, and
`gpubench-run.yml` that allows the `@wasmCloud/ci-maintainers` and
`@wasmCloud/org-maintainers` teams to trigger them. It also allows
the organization's Octo STS GitHub App installation (`octo-sts`), which publishes releases
and triggers the automatic release benchmarks.
The actor entry uses the installation ID with type `IntegrationInstallation`;
the global app ID with type `App` does not authorize these release events.
The policy lives in GitHub settings, not in a workflow file,
so a dispatch from another ref cannot edit it away.

An organization owner with repository admin access, an authenticated `gh` CLI,
and Node.js applies or updates the policy from the repository root with:

```sh
node .github/scripts/bench-restrict-dispatch.mjs
```

The script prints the stored policy. Check that `enforcement` is `active`, the
seven workflow paths are included, and the allowed actors match the two teams
and the Octo STS installation.
Changes to those GitHub teams then take effect without editing workflow YAML.

## 8. AWS bootstrap (S3 + CloudFront + IAM)

One-shot from a workstation authenticated to the AWS account that
should own the bench bucket:

```sh
./scripts/bench/aws/setup-aws.sh \
  --bucket <bucket> \
  --region <region>
```

[`aws/setup-aws.sh`](./aws/setup-aws.sh) is idempotent. It provisions:

| Resource                                   | Detail                                                                                                                                                                                                   |
| ------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **S3 bucket**                              | versioning + AES-256 encryption + public access **fully blocked** + CORS allowing `GET *`                                                                                                                |
| **GitHub OIDC provider**                   | `token.actions.githubusercontent.com` with audience `sts.amazonaws.com`                                                                                                                                  |
| **CloudFront Origin Access Control (OAC)** | sigv4, S3 origin type — replaces the legacy "Origin Access Identity" pattern                                                                                                                             |
| **CloudFront distribution**                | comment `"arewefastyet bench data"`; managed cache policy `CachingOptimized` (respects origin `Cache-Control`); `PriceClass_100` (NA + EU); HTTP/2 + HTTP/3; default `*.cloudfront.net` cert             |
| **Bucket policy**                          | scopes `s3:GetObject` on `history.json` to the **specific** distribution principal via `AWS:SourceArn` — the bucket itself is never reachable directly                                                   |
| **IAM WRITE role**                         | trust pinned to `repo:wasmCloud/wasmCloud:*`; perms: `s3:PutObject` on `runs/*`, `s3:GetObject` + `s3:PutObject` on `history.json`, `s3:ListBucket`, `cloudfront:CreateInvalidation` on the distribution |

The script prints the values to set as repo secrets/vars at the end:

| Repo                              | Setting                                                                                      | Type         |
| --------------------------------- | -------------------------------------------------------------------------------------------- | ------------ |
| `wasmCloud/wasmCloud` (this repo) | `WASMCLOUD_BENCH_AWS_ROLE_ARN`                                                               | secret       |
|                                   | `WASMCLOUD_BENCH_S3_BUCKET`                                                                  | secret       |
|                                   | `WASMCLOUD_BENCH_S3_REGION`                                                                  | secret       |
|                                   | `WASMCLOUD_BENCH_CF_DISTRIBUTION_ID`                                                         | secret       |
|                                   | `WASMCLOUD_BENCH_HOSTNAME` (expected bench host hostname; consumed by `bench-preflight.mjs`) | repo **var** |
| `wasmCloud/arewefastyet` (site)   | `DATA_URL` (e.g. `https://dXXXX.cloudfront.net/history.json`)                                | repo **var** |

`WASMCLOUD_BENCH_HOSTNAME` is set as a **variable** (not a secret) because it's not
strictly sensitive; keeping it out of the repo source is a
defense-in-depth measure rather than a confidentiality requirement.

CloudFront's permanent **Always Free tier** (1 TB egress + 10 M requests
per month) makes data-transfer cost a non-issue for any plausible
dashboard traffic. Storage is ~$0.0001/month for our object sizes.

The site (`wasmCloud/arewefastyet`) reads anonymously through
CloudFront; it has no AWS auth, no IAM role, no AWS secrets.

## 9. Running a bench

### 9.1 Via GitHub (the normal path)

GitHub → **Actions** → **bench** → **Run workflow**:

| Input   | Description                                                                                | Default          |
| ------- | ------------------------------------------------------------------------------------------ | ---------------- |
| `bench` | which bench to run (`http_invoke`, `service_http`, `gungraun`, `wasmtime_baseline`, `wasmtime_serve`, `ids`, `gungraun_plugin`) | `http_invoke`    |
| `ref`   | git ref to bench (branch, tag, sha, or a pull request as `#123` / `pull/123` / `pr/123` — the same spellings bench-compare accepts) | the workflow ref |

A pull-request ref produces a step summary and an uploaded artifact but is
deliberately **not** pushed to S3, so it never lands on the trends timeline —
that timeline tracks merged history, and the run's data row would otherwise
describe code that may never land. Rows from a PR run are labelled `pull/123`;
the exact commit is on the row's `sha` field either way. To compare a PR
against its baseline rather than read its absolute numbers, use **bench-compare**
(§9.4) — that is the workflow built for it.

**Bench types:**

| Bench               | Harness       | Measures                           | Notes                                                                                                                                                          |
| ------------------- | ------------- | ---------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `http_invoke`       | criterion     | wall-clock (ns / req/s)            | wash-runtime HTTP path; cold + hot invocations                                                                                                                 |
| `gungraun`          | gungraun      | CPU instruction count (cachegrind) | instruction profiles with repeated process samples; hot request batches are normalized per request. `gungraun` is the renamed/refreshed `iai-callgrind` (rename landed upstream at 0.17.0) |
| `wasmtime_baseline` | criterion     | wall-clock                         | wasmtime-only baseline for context                                                                                                                             |
| `wasmtime_serve`    | criterion     | wall-clock                         | wasmtime serve subcommand baseline                                                                                                                             |
| `ids`               | criterion     | wall-clock (ns / IDs/s)            | runtime UUID minting (`wash_runtime::ids::now_v7`): a tight loop at 1, 2, 4 and all-cores threads, and one ID per millisecond tick, the rate most host threads mint at |
| `gungraun_plugin`   | gungraun      | CPU instruction count (cachegrind) | host component plugin: the cross-store capability hop, and the plugin's `on-workload-bind` contribution separated from component instantiation. Both are far below what a wall-clock harness can resolve, which is why this is an instruction-count bench rather than a criterion one. Needs `--features host-component-plugins` (added by `run-bench.sh`) plus valgrind — no Apple Silicon support, so it runs on the bench host only |

Instruction benchmarks use explicit process-wide instrumentation windows,
including request work on existing Tokio worker threads and excluding setup and teardown.
Unix test and benchmark builds require libclang (`libclang-dev` on Debian/Ubuntu)
for the profiling bindings.
Profiles collected with the earlier function-name toggles can omit request work
and must not be compared with the corrected instruction counts.

Rust guest fixtures use release LTO and optimize for size,
as the component templates do.
Guest code size affects cold compilation cost;
use the shared inputs in comparison runs to isolate host-runtime changes.
The switch to this profile changed every guest's bytes,
so the trend history shows a cold-start step at that commit that comes from the guests, not the host.
Annotate the dashboard at that commit.

The repository Actions policy restricts dispatch to the maintainer teams and
release account. The single runner serializes dispatched measurements.

### 9.2 Via SSH (manual / debugging)

Useful for "I just want to see what cargo says without rounding through
GitHub":

```sh
ssh -i ~/.ssh/hetzner_bench root@<WASMCLOUD_BENCH_HOST_IP> \
  '. $HOME/.cargo/env && cd /opt/wasmcloud && \
   cargo xtask build-fixtures && \
   cargo bench -p wash-runtime --bench http_invoke'
```

This runs inside the SSH session, so the host's logind drop-in kills it if
the connection drops (§2.1). For a run longer than you'll stay connected,
including `compare-bench.sh` on the host, start it with `systemd-run` as
§2.1 shows.

Manual runs do **not** touch S3 or arewefastyet — only the GitHub
pipeline writes there. The `/opt/wasmcloud` checkout is cloned by the
Ansible playbook and used for these one-offs (it's separate from the
runner's `_work/` workspace).

To pull manual results back to your laptop:

```sh
rsync -e 'ssh -i ~/.ssh/hetzner_bench' -avz \
  root@<WASMCLOUD_BENCH_HOST_IP>:/opt/wasmcloud/target/criterion/ \
  ./bench-results/$(date -u +%Y-%m-%dT%H%M%SZ)/
```

### 9.3 Adding a release to the trends timeline

To populate the **releases** view on arewefastyet, dispatch with
`ref: vX.Y.Z`. The bench workflow checks out that exact tag, and the
resulting JSONL row carries `ref="vX.Y.Z"`, which the site filters and
renders semver-ordered. No special tooling — just dispatch with the
tag.

Tags also auto-bench on `release: published`: every published release
triggers a matrix run across all four benches against the release tag,
so the timeline self-populates without manual dispatch.

### 9.4 Comparison runs (did this PR move the numbers?)

Separate workflow:
[`.github/workflows/bench-compare.yml`](../../.github/workflows/bench-compare.yml).
Pairs the same bench against two refs back-to-back on the bench host
and produces a delta.

**One entry point:** `workflow_dispatch`. Actions → bench-compare → Run
workflow; supply:

- `bench` — which bench to compare (default `gungraun`).
- `ref_a` — baseline ref (default `main`).
- `ref_b` — candidate ref. To compare a PR, paste the PR's head sha
  here (the PR page shows it; `gh pr view <N> --json headRefOid` also
  works).
- `toolchain` — optional common Rust toolchain, such as `1.100.0`.
  The run installs it with rustup, along with the wasm targets the fixtures need.
- `fixtures_ref` — optional source ref for a single build of the HTTP guest fixtures,
  shared by both measured refs. Supported for `http_invoke`, `service_http`, and `gungraun`.
  The fixtures ref must include 711e2e441, where `cargo xtask build-fixtures` started accepting fixture names,
  and both measured refs must include the xtask crate (38c90cd42);
  older refs rebuild the guests during `cargo bench`, so the run refuses them.
  The run builds `wash` from the fixtures ref too, since `wash build` adds its own adapter to P3 guests.

Leaving these controls empty measures each ref with its own build inputs.
Setting both holds the native compiler and guest bytes constant for a host-runtime comparison.
This matters for cold starts: a new guest compiler can emit more functions
and make component compilation slower even when the host runtime's compiler work is unchanged.
The summary records the shared toolchain, fixture source commit, `wash` version, and guest SHA-256 hashes.
Instruction comparisons also require both refs to include the corrected profiling windows from #6072.

**Variance handling:**

All benches run **3× interleaved** (a₁ b₁ a₂ b₂ a₃ b₃).
The comparison reports the median, observed min–max range, and actual sample count for each row.
Async instruction measurements vary with scheduling and background work too;
a single instruction window does not establish a regression.
The ranges are observations, not confidence intervals.
Each comparison iteration runs one process sample, rather than nesting the ordinary runner’s repetitions.
`WASMCLOUD_BENCH_COMPARE_ITERS` overrides the number of interleaved iterations locally.

Ordinary `gungraun*` runs collect three independent process samples by default;
`WASMCLOUD_BENCH_SAMPLES` overrides that count locally.
Their raw profiles are retained under `target/gungraun/sample-<n>/`.
The `gungraun` hot paths measure 32 sequential requests per sample, with setup and teardown excluded.
They use new `*_batch32` identities and the `Ir_per_request` metric,
so normalized results never mix with historical single-request counts.
Cold paths and plugin measurements keep their existing identities and `Ir` metric.

Output: a markdown delta table on the run's step summary,
plus an artifact containing the measurement snapshots, per-run logs, and shared inputs.
Comparison
runs do **not** push to S3 or update `history.json`, and they do
**not** post a comment back to any PR — they are ephemeral by design.

**Why no PR-label trigger (auto-bench a PR on `bench:run`):**

The bench host is a self-hosted runner. `pull_request_target` gives
the workflow access to base-repo secrets and the self-hosted runner
even when the PR is from a fork; the bench host then has to
`git checkout` the PR head to run the bench, at which point
`run-bench.sh`, fixtures, build scripts, and dependency proc-macros
all come from the PR. Even gated on `author_association`, that's a
higher trust bar than we want — every member's PR ends up running
arbitrary code on the bench host with the same trust as merged code.

`workflow_dispatch` requires the dispatcher to read the diff first
and explicitly opt in, which is the trust model we want for this
particular runner. The bench job has no AWS permissions and no
`pull-requests: write` permission, so a malicious comparison ref
cannot exfiltrate the WRITE role or comment on PRs.

### 9.5 Guest memory pressure test

The `memory_pressure` bench compares `enforce` and `growth`
under real Linux cgroup v2 limits,
with copy-on-write (CoW) both enabled and disabled.
It is a pass/fail diagnostic, not a trend benchmark:

- Most admission counts follow from the budgets alone.
  Per store, `enforce` charges all declared bytes to `G`.
  `growth` leaves `min(declared, 2 MiB)` per memory uncharged against `I`
  and charges the rest to `G`, so the bound is the smaller of the two quotients:
  `I / 2 MiB` for a sparse 2 MiB memory, but `G / 6 MiB` for an 8 MiB one.
- The bench records that bound with every case;
  summaries show `admitted / budget`.
  It checks that the reservations match the stores it admitted,
  not that admission reached the bound.
- What only a container shows is where the process guard,
  CoW, and transparent huge pages (THP) stop admission earlier,
  whether late writes OOM the container,
  and the cgroup's peak memory.

On the Linux bench host:

```bash
CARGO_TARGET_DIR=target scripts/bench/run-bench.sh memory_pressure \
  --memory-mib 384 512 --repeats 3
```

For a local Docker run, including on macOS, invoke the same Rust runner directly:

```bash
cargo run -p bench-tools -- memory-pressure --memory-mib 384 512 --repeats 3
```

#### What runs

- `bench-tools memory-pressure` builds the locked bench
  in the repository's pinned Rust toolchain image (an 8 GiB build container),
  then runs each case sequentially in a fresh container.
- Each measured container has two CPUs, the requested memory limit (384–2048 MiB),
  no swap, and no network. The bench runs as PID 1; the runner and build stay outside its cgroup.
- The runner passes the whole case to the bench as JSON in `WASH_PRESSURE_CASE`.
- Repeats run outermost, so host drift spreads across every case.
- Build caches use the named volumes `wash-pressure-target` and `wash-pressure-registry`
  (`--target-volume`, `--registry-volume`).
  Do not rebuild into the same target volume while a pressure run is using its binary.

The default matrix covers 384 and 512 MiB, all four shapes, both modes, and CoW on/off.
Use three repeats for regression checks.

The engine uses the runtime's budget defaults
(`G = 75%` of the limit, `I = 4 × G`, the process guard at 90%)
unless `--guest-memory-mib` or `--initial-cap-mib` overrides them.
Pool settings are not production defaults:
a 64 MiB heap ceiling per memory and 8192 memories.
Each slot still reserves wasmtime's default address space plus guard.
The bench refuses a case whose budgets would admit more memories than the pool holds.
It must never lower the initial cap to make a runtime-default case fit.
Use a smaller container limit, or an explicit lower-cap comparison.
Summaries label the cap policy, and explicit budget overrides appear in case names.
Fuel is off, and the build uses `--no-default-features`.

Admission runs without pauses, as a burst of real starts would.
The process guard refreshes its own reading at most every 50 ms,
so a guard-limited count includes whatever was admitted between readings.
Up to four threads then write together, and every store stays alive
until the `touched` sample.

| Shape | Initial memory | Initial data | Admission writes | Final writes |
| --- | --- | --- | --- | --- |
| `sparse` | One 1 MiB memory | 4 KiB | First 64 KiB | Same 64 KiB |
| `data-heavy` | One 8 MiB memory | 8 MiB | First 64 KiB | Same 64 KiB |
| `multiple` | Four 1 MiB memories in separate core modules | 4 KiB each | First 64 KiB of each | Same 64 KiB of each |
| `dirty` | One 1 MiB memory | 4 KiB | First 64 KiB | Every initial page |

`--dirty-mib 2` selects 2 MiB for the last shape.
Results at 2 MiB depend on the kernel's THP policy:

- With CoW off, each memory is anonymous.
  Under THP `always`, a 2 MiB-aligned 2 MiB memory faults in a whole huge page
  on its first write, so the guard stops admission early.
- With CoW on, each memory maps the image, which `shmem_enabled` governs instead.
- A 1 MiB memory cannot hold a huge page, so it stays sparse until the final writes.

The bench records both THP settings with every case.
Compare runs only across hosts with the same policy.

Other selectors:

- `--modes enforce growth` and `--cow on off` select subsets.
- `--initial-cap-mib` applies only to `growth`.
- `--require-runtime-defaults` requires sparse growth coverage and rejects both budget overrides.

To focus on late writes, then compare a smaller initial allowance:

```bash
cargo run -p bench-tools -- memory-pressure \
  --shapes dirty --memory-mib 384 768 --dirty-mib 2 --repeats 3

cargo run -p bench-tools -- memory-pressure \
  --shapes dirty --memory-mib 768 --guest-memory-mib 256 \
  --initial-cap-mib 288 --repeats 3
```

See the runtime's [sizing guidance](../../crates/wash-runtime/README.md#sizing-guest-memory-in-containers)
for the budget calculation and its physical-memory assumptions.

#### Results

- `<target>/pressure/memory_pressure.json` holds a list of `bench_tools::pressure::Report`.
  `--target-dir` selects the target directory; it otherwise follows `CARGO_TARGET_DIR`, then `target/`.
- A timestamped directory beside it holds the build log,
  revision and working-tree patch, image ID, and per-case logs, reports, and Docker state.
- Each report records samples at `baseline`, `ready`, `touched`, and `released`:
  stores, guest reservations, process footprint, cgroup current and peak memory,
  page-table and kernel memory from `memory.stat`, and refusal counters.
  It also records the kernel, architecture, THP policies, CPUs, and actual limits.
- Every 128 MiB of admitted initial memory (128 sparse or 16 data-heavy stores),
  the report atomically replaces a separate `last_admission` snapshot.
  An early OOM reports admission as unknown with the last observed count.
  This snapshot cannot satisfy a missing `ready` checkpoint.
- The bench checks the guest accounting before it writes each completed checkpoint:
  - At `ready`, the reservations must equal the retained memories and stay within their budgets.
  - At `touched`, they must not have changed during writes.
  - At `released`, both counters must be back at zero.
- A peak from an OOM case is unknown unless captured before the kill,
  so OOM cases report no peak.

#### Outcomes

A case passes as either of these:

- **Completed**: all four samples, exit 0, and evidence that admission stopped
  on memory pressure (a refusal or the guard over its limit).
- **Expected late-write OOM**: a `growth` `dirty` case that Docker reports as OOM-killed
  with exit 137, after the `ready` sample and before `touched`.
  This is the overcommit risk the test demonstrates.
  The writes must also be unable to fit:
  cgroup usage at `ready`, plus the declared bytes that admission had not already written,
  exceeds the limit.
  That counts host overhead without accepting an OOM a small initial cap should prevent.

Anything else fails the run:

- exit 137 without Docker's OOM flag
- an OOM before admission completed, in `enforce`, or in a non-`dirty` shape
- a late-write OOM whose writes should have fit
- a timeout, or a failed accounting check
- a `dirty` case that completed although its full writes exceed the limit

A failed case's report carries the last lines of the bench's stderr,
including the runtime's own guard and budget warnings.
A runner error, such as a stalled Docker command, fails that case and the run continues;
only SIGINT or SIGTERM stops the remaining cases.
A guard or eager allocation can bound admission early enough that `growth` survives,
so OOM is not required on every kernel.
This test demonstrates overcommit behavior;
it does not certify application sizing or make an expected OOM acceptable in production.

#### Cancellation and CI

- Docker control commands time out after 30 seconds (`--docker-timeout`).
- SIGINT and SIGTERM interrupt builds, measurements, and control commands.
- Cleanup is registered by name before container creation and runs even after cancellation.
  Removal waits at most five seconds, or `--docker-timeout` if shorter;
  a failed removal prints the container name for manual cleanup.
- The `bench` workflow lists `memory_pressure` in `DIAGNOSTIC_BENCHES`:
  dispatch-only, never in the release subset, and never published.
  It renders the summary and uploads the evidence even when cases fail.
  Its cleanup stops Docker so the next bench's pre-flight sees the usual idle host.
- The workflow's `args` input passes runner flags through, for example
  `gh workflow run bench.yml -f bench=memory_pressure -f args='--memory-mib 384 2048 --repeats 3'`.

The standard reporting commands read pressure results:

```bash
cargo run -p bench-tools -- summary --bench memory_pressure --target-dir target
cargo run -p bench-tools -- jsonl --bench memory_pressure --target-dir target
```

Classifier and schema tests run without containers:

```bash
cargo test -p bench-tools
```

#### Automatic regression check

The `memory-pressure` workflow runs for PRs that change runtime memory code,
the pressure harness, or dependency/toolchain configuration, and for merge groups.
It uses a disposable GitHub-hosted ARM64 runner, not the dedicated bench host.
The check runs the full default matrix three times with `--require-runtime-defaults`:
96 cases, including strict controls and late-write cases.
Failure logs, admission snapshots, Docker OOM state, and a Markdown summary
are retained as artifacts. Maintainers can require the `gate-memory-pressure` status
in branch protection; adding the workflow does not change that setting.

## 10. Pre-flight assertions

[`bench-preflight.mjs`](../../.github/scripts/bench-preflight.mjs) runs first in every CI bench job.
It refuses to proceed if the host has drifted from the baseline,
because measurements on a drifted host are useless and shouldn't end
up on the dashboard.

The workflows run it from their own commit (`github.workflow_sha`), not the
benched ref, so an old tag gets today's checks.

The expected hostname comes from the repo variable for the host label in
`WASMCLOUD_BENCH_HOST_LABEL` (default `hetzner`): `WASMCLOUD_BENCH_HOSTNAME`
for the dedicated host, `WASMCLOUD_BENCH_<LABEL>_HOSTNAME` for others (§6.2).
The workflow passes the repo variables in as `WASMCLOUD_BENCH_REPO_VARS`;
local runs export the variable itself from 1Password. Keeping the value out
of the script avoids broadcasting the box's identity in the public repo.

Hard-checked invariants:

| Check                                | Expected                                               |
| ------------------------------------ | ------------------------------------------------------ |
| `hostname`                           | the host label's hostname variable                     |
| `nproc`                              | `6` *(nosmt, or `${WASMCLOUD_BENCH_EXPECTED_NPROC}`)*  |
| `scaling_governor` on every CPU      | `performance`                                          |
| `/sys/devices/system/cpu/isolated`   | `5` *(or `${WASMCLOUD_BENCH_ISOLATED_CPU}`; see §4.2)* |
| `/proc/mdstat` resync                | not in progress                                        |
| 1-min loadavg                        | < 1.0  *(box should be idle)*                          |
| `$CARGO_TARGET_DIR`                  | exists, writable                                       |
| Free space on the target dir's mount | ≥ 5 GiB                                                |
| `cargo` binary                       | `$HOME/.cargo/bin/cargo` exists                        |
| Closed login sessions                | no processes left in one *(names each PID; §2.1)*      |
| Docker daemon                        | stopped, except for k6bench and `memory_pressure`      |

If any check fails, the job aborts with a `::error::` annotation
explaining which invariant is violated. Fix the host (or fix the
script if the invariant should be relaxed) and re-dispatch.

## 11. What gets stored where

Per-run uploads (private; only the WRITE role can read):

```text
s3://<bucket>/runs/<YYYY-MM-DD>/<short-sha>/<run-id>/<bench>/
  ├─ criterion.tar.zst   raw criterion data (samples, estimates, SVG reports)
                         only present for criterion-based benches
  ├─ gungraun.tar.zst    raw gungraun output (summary.json, callgrind.out, …)
                         only present for the gungraun bench
  ├─ results.jsonl       one JSON row per (group, param, metric) for trend tools
  ├─ metadata.json       run-level facts (git, host, kernel, timestamps, run URL)
  └─ run.log             cargo bench stdout/stderr
```

Aggregate (publicly readable through CloudFront only — S3 itself is
not reachable):

```text
s3://<bucket>/history.json
  - JSON array of every (group, param, metric) row from every run.
  - Deduped by (sha, bench, group, param, run_attempt, metric, host_label), sorted
    by timestamp. A row without host_label is a hetzner row.
  - Cache-Control: max-age=60.
  - CloudFront invalidation issued after each push.
  - Capped to last 365 days by HISTORY_MAX_AGE_DAYS.
```

`bench-push-results.mjs` retries the `history.json` merge with S3
conditional writes if another publisher updates it first.

**Row schema.** Every row carries `metric` (the measurement name) and
`value` (the measurement). Criterion rows additionally carry the
original sibling statistics so older renderers keep working through
the schema bump.
Gungraun rows carry the sample median in `value`, plus `sample_count`,
`min_value`, `max_value`, and `requests_per_sample`.
Batched hot paths use `Ir_per_request` and `instructions/request`; other instruction rows use `Ir` and `instructions`.
These ranges are not confidence intervals.

Criterion row (`metric: "mean_ns"`):

```json
{
  "bench": "http_invoke",
  "group": "cold_invocation",
  "param": "p2",
  "sha": "...", "short_sha": "...", "ref": "main",
  "run_id": "...", "run_attempt": "1",
  "timestamp": "2026-05-08T17:21:20Z",
  "host": "<WASMCLOUD_BENCH_HOSTNAME>",
  "host_label": "hetzner",
  "kernel": "6.8.0-100-generic",
  "cpus_online": 6,
  "metric": "mean_ns",
  "value": 78667741.74,
  "throughput": {"Elements": 256},
  "mean_ns": 78667741.74,
  "median_ns": 77841173.62,
  "std_dev_ns": 1770558.62,
  "ci_low_ns": 77764094.17,
  "ci_high_ns": 79841655.92
}
```

gungraun hot-path row (`metric: "Ir_per_request"`):

```json
{
  "bench": "gungraun",
  "group": "http",
  "param": "hot_invocation_batch32.p2",
  "sha": "...", "short_sha": "...", "ref": "main",
  "run_id": "...", "run_attempt": "1",
  "timestamp": "2026-05-08T17:21:20Z",
  "host": "<WASMCLOUD_BENCH_HOSTNAME>",
  "host_label": "hetzner",
  "kernel": "6.8.0-100-generic",
  "cpus_online": 6,
  "metric": "Ir_per_request",
  "value": 234567.5,
  "unit": "instructions/request",
  "better": "lower",
  "requests_per_sample": 32,
  "sample_count": 3,
  "min_value": 234100.0,
  "max_value": 235000.0
}
```

Density row (`scale_density`, from `<target>/density/<bench>.json`): no
`throughput`; like k6 rows, each carries its own `unit` and which way is
`better`. Metrics are `served_workloads`, `binding_limit`,
`marginal_bytes_per_workload`, `baseline_footprint_bytes`, `starts_per_sec`,
`start_p99_ms`, `request_p99_ms`, `spin_down_ms` and `cpu_ms_per_start`, each
present only when measured:

```json
{
  "bench": "scale_density",
  "group": "density",
  "param": "warm",
  "sha": "...", "ref": "main", "...": "...",
  "metric": "served_workloads",
  "value": 3250,
  "unit": "workloads",
  "better": "higher"
}
```

Under a preset's group (`--group`, such as `density-max`), each flavour's
metric rows are followed by one `ramp` row, when the run took steps: the steps
thinned to at most 80, evenly spread and always keeping the last clean one, as
one column per figure. A rate or latency that was not measured is `null`.
`value` is how many steps the run took before thinning. It has no `better`, so
it is not a trend; the trends and compare pages leave it out, and the density
page draws it. The default `density` series has no ramp rows.

```json
{
  "bench": "scale_density",
  "group": "density-max",
  "param": "warm-growth-layout64MiB+64KiB",
  "sha": "...", "ref": "main", "...": "...",
  "metric": "ramp",
  "value": 142,
  "unit": "steps",
  "flavour": "warm",
  "stop": "max-process-memory (7705 growths refused)",
  "guest_memory_mode": "growth",
  "memory_limit_bytes": 107374182400,
  "baseline_footprint_bytes": 810094592,
  "marginal_bytes_per_workload": 84440,
  "peak_starts_per_sec": 45529.0,
  "steps": {
    "workloads": [10000, 30000, "..."],
    "footprint_bytes": [1760358400, 3458715648, "..."],
    "starts_per_sec": [27759.0, 32442.0, "..."],
    "requests_per_sec": [152520.0, 158741.0, "..."],
    "request_p50_ms": [0.612, 0.513, "..."],
    "request_p99_ms": [1.132, 1.037, "..."],
    "clean": [true, true, "..."]
  }
}
```

The `throughput` field on criterion rows is captured from criterion's
`benchmark.json` and tells the renderer whether to display this row as
time (latency-style) or as ops/sec (throughput-style). gungraun rows have no
throughput field — instruction counts are unit-less in that sense.

## 12. Re-staging from scratch

If the host is hosed (kernel panic, disk corruption, want to bump the
base OS, want to relocate to a different box):

1. **Re-arm Hetzner Rescue** in Hetzner Robot, reboot.
2. **Refresh local host keys** — rescue's keys differ from the installed system's:
   ```sh
   ssh-keygen -R <WASMCLOUD_BENCH_HOST_IP>
   ssh-keyscan -t rsa,ecdsa,ed25519 <WASMCLOUD_BENCH_HOST_IP> >> ~/.ssh/known_hosts
   ```
   (Verify fingerprints against the rescue's MOTD.)
3. **Stage:** `./scripts/bench/stage-hetzner.sh`. After reboot, refresh
   host keys *again* — `installimage` regenerated them.
4. **Provision:** `cd scripts/bench/ansible && ansible-playbook provision.yml` (see §5).
5. **Re-register the runner:** generate a fresh registration token,
   then `sudo WASMCLOUD_BENCH_RUNNER_TOKEN=<X> bash scripts/bench/install-runner.sh`.
6. **GitHub side:** in repo Settings → Actions → Runners, remove the
   old offline runner entry.

No state worth preserving lives on the box — bench results are already
in S3.

## 13. Troubleshooting

### Runner is stuck "offline" in GitHub

```sh
ssh -i ~/.ssh/hetzner_bench root@<WASMCLOUD_BENCH_HOST_IP> \
  'systemctl status actions.runner.* | head -30'
```

If the service crashed: `journalctl -u actions.runner.* -n 100`.
Common cause is GitHub revoked the registration; re-register with a
fresh token.

### `nproc` returns 12 instead of 6

`nosmt` didn't apply. Check:

```sh
cat /proc/cmdline                           # should contain "nosmt"
ls /etc/default/grub.d/zz-bench.cfg         # should exist
update-grub && reboot
```
Hetzner's `/etc/default/grub.d/hetzner.cfg` resets `GRUB_CMDLINE_LINUX_DEFAULT`,
which is why we ship our setting in a `zz-`-prefixed drop-in that sorts
*after* it (see §4.1).

### Governor isn't `performance`

```sh
systemctl status cpu-performance.service
for f in /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor; do cat "$f"; done
```
If the service is enabled but not active, `systemctl start cpu-performance.service`.
If sysfs writes fail, the CPU's cpufreq driver isn't the expected one
(verify `cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_driver`).

### mdraid is resyncing

```sh
cat /proc/mdstat
```
Resync runs after every fresh install (~30 min on these disks). Wait
it out before benching — the I/O contention will skew numbers. The
preflight script already refuses to run during a resync.

### Pre-flight: processes left by a closed login session

The message names each session, PID and command line, and the command that
stops each session. Stop by session rather than by PID, since PIDs can be
reused by the time you act, and `kill` can't clear a zombie:

```sh
sudo loginctl terminate-session <id>                 # session still "closing"
sudo systemctl kill --signal=KILL session-<id>.scope # session logind no longer knows
```

Then re-dispatch. The check re-scans for about 15 s before failing, so a
session logind is already stopping doesn't fail the job. If the host lets
such work survive at all, its logind drop-in is missing: apply
`ansible-playbook provision.yml --tags logind` (§2.1).

If the check fails with `can't check login sessions`, `loginctl` itself
failed (missing, or D-Bus/logind down). Fix logind
(`systemctl status systemd-logind`) before re-dispatching.

### Pre-flight: `docker daemon is running`

Docker is socket-activated, so anything still polling the socket starts it
again after `sudo systemctl stop docker.service`. The usual one is work from
a dropped SSH session, which the closed-login-session check names. If that
check passed, look for a client outside a login session (`systemd-cgls`,
`systemctl list-units --type=service --state=running`).

### `bench-push-results.mjs` fails with `AccessDenied`

The most common cause is the WRITE role policy missing one of the
permissions added later (e.g., `cloudfront:CreateInvalidation`).
Re-run `./scripts/bench/aws/setup-aws.sh --bucket … --region …` —
it's idempotent and will reconcile the inline policy.

### Site shows stale data

Two-minute lag is normal (`Cache-Control: max-age=60` + browser
cache). For longer staleness:
1. Verify the publisher job's `push results to s3 + invalidate CloudFront` step
   logged the invalidation ID.
2. Check the distribution: `aws cloudfront list-invalidations --distribution-id <id>`.
3. As a last resort, force-refresh: `aws s3 cp s3://<bucket>/history.json /dev/null`
   then `aws cloudfront create-invalidation --paths "/history.json"`.

## 14. Files in this directory

| File                                                                                                           | Purpose                                                                                                                                                                                                                   |
| -------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`README.md`](./README.md)                                                                                     | This runbook                                                                                                                                                                                                              |
| [`hetzner-autosetup.cfg.tmpl`](./hetzner-autosetup.cfg.tmpl)                                                   | `installimage` config template — `__BENCH_HOSTNAME__` substituted by stage-hetzner.sh at upload time                                                                                                                      |
| [`hetzner-postinstall.sh`](./hetzner-postinstall.sh)                                                           | Chroot hook: `nosmt` + perf governor                                                                                                                                                                                      |
| [`op-env.sh`](./op-env.sh)                                                                                     | `source`-only helper: pulls `WASMCLOUD_BENCH_HOST_IP` / `WASMCLOUD_BENCH_HOSTNAME` / `WASMCLOUD_BENCH_HOST_IPV6` from the 1Password item `WASMCLOUD_BENCH_BOX` into the current shell                                     |
| [`stage-hetzner.sh`](./stage-hetzner.sh)                                                                       | Phase 1 from your laptop: rescue → installed OS                                                                                                                                                                           |
| [`ansible/`](./ansible/)                                                                                       | Phase 2 from your laptop: deps + Rust + valgrind + gungraun-runner + repo + kernel cmdline + perf governor. Idempotent; re-run to apply drift or as the "patch a live box without re-staging" path (`--tags kernel`) |
| [`install-runner.sh`](./install-runner.sh)                                                                     | Phase 3 on the host: registers the GH Actions runner under the `bench` user and wires it to the shared bench tools in `/usr/local` (installed by `provision.yml`). Kept as bash because runner registration takes a one-shot token whose lifecycle is awkward to model declaratively.             |
| [`../../.github/scripts/bench-preflight.mjs`](../../.github/scripts/bench-preflight.mjs)                       | CI step: refuses to bench on a drifted host (env: `WASMCLOUD_BENCH_HOST_LABEL` + its hostname variable). GHA-only — runs via `node` from the workflow.                                                                                              |
| [`run-bench.sh`](./run-bench.sh)                                                                               | CI step + local: invokes `cargo bench`, writes a run log. Stays bash because compare-bench.sh invokes it on the host for local operator runs.                                                                             |
| [`../../.github/scripts/bench-sessions.mjs`](../../.github/scripts/bench-sessions.mjs)                         | Pre-flight helper: finds processes left in a closed login session (§2.1).                                                                                                                                                                        |
| [`../../.github/scripts/bench-push-results.mjs`](../../.github/scripts/bench-push-results.mjs)                 | Prepares the data artifact on the bench host, then publishes it to S3 from a hosted job.                                                                                    |
| [`compare-bench.sh`](./compare-bench.sh)                                                                       | Pair-bench script: runs one bench against two refs with three interleaved samples per side and snapshots per-iteration data                                                                                               |
| [`../../crates/bench-tools/`](../../crates/bench-tools/)                                                       | Rust binary that parses criterion + gungraun output and renders the JSONL trend rows, the step-summary markdown, and comparison deltas — see "Data processing" below                                                     |
| [`build-history.sh`](./build-history.sh)                                                                       | Maintenance: rebuild `history.json` from scratch by scanning all per-run JSONL in S3                                                                                                                                      |
| [`aws/setup-aws.sh`](./aws/setup-aws.sh)                                                                       | One-shot: bucket + OAC + CloudFront + WRITE role                                                                                                                                                                          |
| [`../../.github/workflows/bench.yml`](../../.github/workflows/bench.yml)                                       | Trends pipeline (workflow_dispatch + release auto-trigger)                                                                                                                                                                |
| [`../../.github/workflows/bench-run.yml`](../../.github/workflows/bench-run.yml)                               | One bench measurement and its separate GitHub-hosted publisher                                                                                                                                                             |
| [`../../.github/workflows/bench-compare.yml`](../../.github/workflows/bench-compare.yml)                       | Comparison pipeline (workflow_dispatch only — see §9.4 for the rationale against a PR-label trigger)                                                                                                                      |
| [`../../.github/workflows/bench-host-checks.yml`](../../.github/workflows/bench-host-checks.yml)               | Monthly upstream-version checks (no bench-host involvement; opens / updates / auto-closes a tracking issue per check — see §15)                                                                                           |
| [`../k6bench/`](../k6bench/README.md) + [`../../.github/workflows/k6bench.yml`](../../.github/workflows/k6bench.yml) | System-level k6 load tests on a kind cluster, same host and S3/history.json pipeline (`bench: "k6"`); own README |
| [`../../.github/workflows/k6bench-run.yml`](../../.github/workflows/k6bench-run.yml)                           | One k6 measurement and its separate GitHub-hosted publisher                                                                                                                                                                |
| [`../../.github/scripts/bench-check-runner-version.mjs`](../../.github/scripts/bench-check-runner-version.mjs) | Compares `RUNNER_VERSION` in `install-runner.sh` to the latest actions/runner release; runs from bench-host-checks.yml                                                                                                    |

Sensitive values (the bench host's IP, IPv6, and hostname) are kept in
1Password rather than in the repo. See §1 and §6.

### Data processing: `crates/bench-tools`

[`crates/bench-tools`](../../crates/bench-tools/) is the Rust binary
that does the structured-data side of the pipeline. Three subcommands:

| Subcommand                                                     | Used by                                                       |
| -------------------------------------------------------------- | ------------------------------------------------------------- |
| `bench-tools jsonl --bench <name>`                             | `bench-push-results.mjs` (writes `results.jsonl`)             |
| `bench-tools summary --bench <name>`                           | `.github/workflows/bench.yml` (writes `$GITHUB_STEP_SUMMARY`) |
| `bench-tools delta` (reads env vars set by `compare-bench.sh`) | `compare-bench.sh` (writes `delta.md` + stdout)               |

Design boundary: **structured-data parsing + rendering lives in Rust;
process orchestration lives in bash (or `.mjs` for GHA-only steps)**.
`bench-tools` parses criterion's `estimates.json` + `benchmark.json`
and valgrind's `callgrind.out` events/summary lines into typed
`serde` structs, then renders markdown or JSONL out the other side.
The shell/JS callers drive the pipeline (SSH, git checkouts,
`cargo bench`, `aws s3 cp`) — those operations are shell-shaped and
spawning subprocesses stays the right tool.

Build is implicit: each invocation site uses `cargo run -p bench-tools
--quiet -- <subcommand>`. Cargo's incremental build keeps the cost
near zero after the first invocation per run. `compare-bench.sh`
explicitly `cargo build`s the binary *before* it starts switching the
worktree across refs, so the renderer stays constant across the two
sides of a comparison.

## 15. Dependency cadence

Bench hosts have an unusual constraint: most ops advice ("patch aggressively")
trades off against measurement stability. The pinned dependency stack splits
into layers, each with its own cadence.

| Layer                                  | Cadence                                           | Pin location                                                                                       | Notes                                                                                                                                                                                                                  |
| -------------------------------------- | ------------------------------------------------- | -------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Ubuntu security patches                | continuous (auto)                                 | `unattended-upgrades` (default-on in Noble)                                                        | Only the `-security` pocket. sshd / openssl / glibc fixes go in continuously; kernel held back.                                                                                                                        |
| Kernel                                 | quarterly, deliberate                             | apt — held back implicitly because we don't run blanket `apt upgrade`                              | Scheduler / cgroup / cpufreq behavior is the measurement substrate. A kernel jump can shift `gungraun` Ir counts and criterion p99 in ways that look like regressions. Annotate the dashboard with the bump date.      |
| glibc / libstdc++                      | with the kernel                                   | apt                                                                                                | Same reason.                                                                                                                                                                                                           |
| valgrind                               | yearly, or when gungraun asks for it              | apt                                                                                                | Major valgrind bumps have historically renamed cachegrind event columns; our `Ir` parser is robust to that, but verify.                                                                                                |
| Rust toolchain                         | rolls with `rust-toolchain.toml` (monthly stable) | repo file                                                                                          | No bench-host-specific pin.                                                                                                                                                                                            |
| `gungraun` crate + runner              | when the bench fails to start, or yearly          | `crates/wash-runtime/Cargo.toml`, resolved in `Cargo.lock`                                          | Bump the dep in `Cargo.toml` and `cargo update -p gungraun`; `provision.yml` installs the matching `gungraun-runner` (derived from the **resolved** `Cargo.lock` version — a caret req resolves up to the latest patch) to the shared `/usr/local`; until it is re-run, `run-bench.sh` installs a per-version copy itself. gungraun enforces crate-vs-runner equality at run time.                       |
| Node.js                                | quarterly (with the kernel bump)                  | `provision.yml` (`node_lts_major`)                                                                 | Bump to the current active LTS line. Built-ins-only scripts; Node version changes are usually low-risk.                                                                                                                |
| GitHub Actions runner agent            | monthly check, bump on changelog review           | `install-runner.sh` (`RUNNER_VERSION` + `RUNNER_SHA256_*`)                                           | Auto-tracked via [`bench-host-checks.yml`](../../.github/workflows/bench-host-checks.yml); see below.                                                                                                                  |
| Action SHA pins (`actions/checkout@…`) | weekly via Dependabot                             | `.github/workflows/*.yml`                                                                          | Low risk — these execute on hosted runners, not the bench host.                                                                                                                                                        |
| AWS CLI v2                             | yearly                                            | `install-runner.sh` (curl from official zip)                                                       | Unpinned; we just pull whatever's current at install time.                                                                                                                                                             |
| Docker, kind, kubectl, helm, k6 (k6bench) | quarterly (with the kernel bump) | `provision.yml` (`k6bench_tools` / `k6bench_archives`, URL + sha256) | kubectl tracks the kind node image pinned in `scripts/k6bench/kind-config.yaml`; bump both together. Docker is Ubuntu's `docker.io` plus `docker-buildx`, socket-activated. |

### Monthly: the actions/runner version check

[`bench-host-checks.yml`](../../.github/workflows/bench-host-checks.yml) runs on
the 1st of each month and on `workflow_dispatch`. Today it has one job —
`runner-version` — which compares the `RUNNER_VERSION` pinned in
[`install-runner.sh`](./install-runner.sh) against the latest release of
[actions/runner](https://github.com/actions/runner/releases). If they differ it
opens a tracking issue with the upstream release notes inline so you can scan
whether the bump needs care (new `config.sh` flags, system-dep changes,
deprecations). Re-runs of the workflow update the same issue in place; the
issue auto-closes once `RUNNER_VERSION` catches up to upstream.

To accept a bump:

1. Note the SHA-256s from the release page's assets — `actions-runner-linux-x64-<version>.tar.gz` and `actions-runner-linux-arm64-<version>.tar.gz`.
2. Bump `RUNNER_VERSION`, `RUNNER_SHA256_X64` and `RUNNER_SHA256_ARM64` in `install-runner.sh` together.
3. On the bench host: stop the service, deregister with a fresh removal token, `rm -rf /opt/actions-runner`, re-run `install-runner.sh`. See §6 for the full re-registration flow.

### Quarterly: bench-host maintenance window

Once a quarter (~1 hour), do the bench-host-specific bumps together so the
dashboard shows one annotated step instead of N small ones:

1. Re-source `op-env.sh`.
2. Bump apt: `apt update && apt upgrade` on the bench host. This is where
   kernel + glibc + valgrind move forward.
3. Re-run `ansible-playbook provision.yml` — picks up the `node_lts_major`,
   `gungraun_version` bumps you've staged in the repo.
4. If the kernel cmdline drop-in changed: reboot the host.
5. Verify with `cat /etc/wasmcloud-bench-stage` + the `nproc`/`isolcpus` checks
   from §4.
6. Trigger one of each bench against `main` before and after via
   `workflow_dispatch`; annotate the dashboard with the bump date so the
   inevitable step-change is documented.

## 16. Out of scope

Deliberately not built; document the "why not yet" so the next person
doesn't reinvent or reattempt without context.

- **Comment-driven dispatch** (e.g. `@rust-timer queue` style) —
  needs a fine-grained PAT or GH App. Worth doing once we want PR
  authors to dispatch their own benches.
- **Lifecycle expiry** on `runs/*/criterion.tar.zst` — to cap
  long-term storage. Add a 180-day rule to the bucket lifecycle when
  storage cost ever shows up on the bill (currently ≪ $0.01/mo).
- **Multi-host fan-out** — bench numbers across architectures
  (aarch64, Apple silicon) or multiple x86_64 baselines. Requires
  new runner labels and a host dimension in the per-row schema.
- **Auto-regression alerting** — Slack/issue post when a bench
  regresses by N % with non-overlapping CI vs. baseline. The data
  is in S3 already; the consumer is missing.
- **CPU isolation / RT scheduling** — see §4.4. Add only if numbers
  start showing variance we can't explain.
- **Custom CloudFront domain** (`data.https://wasmcloud.github.io/arewefastyet`) —
  optional polish; would need an ACM cert in `us-east-1` validated
  via Cloudflare DNS, then attached to the distribution.
