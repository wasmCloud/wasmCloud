#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]
#![cfg_attr(all(test, coverage_nightly), allow(unstable_features))]
//! Workspace task runner (the cargo-xtask pattern).
//!
//! Run via the `cargo xtask <task>` alias defined in `/.cargo/config.toml`.
//!
//! The primary task is `build-fixtures`, which compiles the wash-runtime
//! wasm test fixtures and stages them under `tests/wasm/`.
//! Run build-fixtures once, then the tests read `.wasm` files via `include_bytes!`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

mod coverage;
mod e2e_images;
mod fixture_wit;
mod fixtures;
mod fuzz;
#[cfg(test)]
#[path = "../../fuzz/src/fuzzer.rs"]
mod fuzz_adapter;
mod protos;
mod scale_density;
mod wit_deps;

use fixtures::{P2_FIXTURES, P3_FIXTURES};

#[derive(Parser)]
#[command(name = "xtask", about = "wasmCloud workspace tasks", version)]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Stage release fuzz harnesses or verify their dependency lockfile.
    Fuzz {
        #[command(subcommand)]
        task: fuzz::Task,
    },
    /// Collect, report, and check native Rust coverage (or run one stage).
    Coverage {
        #[command(subcommand)]
        task: Option<coverage::Task>,
    },
    /// Build the wash-runtime wasm test fixtures into
    /// `crates/wash-runtime/tests/wasm/`.
    BuildFixtures {
        /// Build only these fixtures (by directory name); all of them if none.
        names: Vec<String>,
    },
    /// Resolve the WIT of every fixture `wash build` fetches for, using only
    /// local overrides and no registry access.
    CheckFixtureWit {
        /// Fixture root; defaults to crates/wash-runtime/tests/fixtures.
        fixtures: Option<PathBuf>,
    },
    /// Verify vendored WIT deps under `crates/wash-runtime/wit/deps/` match
    /// the canonical packages in `wit/` and contain no symlinks.
    CheckWitDeps,
    /// Copy canonical `wit/<pkg>/wit/*.wit` files into matching
    /// `crates/wash-runtime/wit/deps/` directories as regular files. After a
    /// version bump, add the new version beside the other ones.
    SyncWitDeps,
    /// Regenerate the committed protobuf bindings in
    /// `crates/wash-runtime/src/washlet/generated/` from
    /// `/proto/wasmcloud/runtime/v2`. CI fails if they drift.
    GenerateProtos,
    /// Build the runtime-operator e2e fixture components, deploy the in-cluster
    /// oci-registry, and push the fixtures into it. Configured via env
    /// (E2E_IMAGES_MODE, E2E_FIXTURES_DIR); see the e2e_images module.
    E2eImages,
    /// Run the host density benchmark (`crates/bench-scale`) in release mode,
    /// forwarding every argument; `cargo xtask bench-scale --help` lists them.
    BenchScale {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run wash-runtime's `scale_density` bench with a density, core-sweep or
    /// stock preset; `crates/wash-runtime/benches/scale_density.md` lists them.
    ScaleDensity {
        preset: scale_density::Preset,
        /// Where each run's JSON report and log go; `<target>/scale-density`
        /// by default.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let workspace = workspace_dir().context("failed to locate workspace root")?;
    match cli.task {
        Task::Fuzz { task } => fuzz::run(&workspace, task),
        Task::Coverage { task } => coverage::run(&workspace, task),
        Task::BuildFixtures { names } => build_fixtures(&workspace, &names),
        Task::CheckFixtureWit { fixtures } => fixture_wit::run(
            &fixtures.unwrap_or_else(|| workspace.join("crates/wash-runtime/tests/fixtures")),
        ),
        Task::CheckWitDeps => wit_deps::check(&workspace),
        Task::SyncWitDeps => wit_deps::sync(&workspace),
        Task::E2eImages => e2e_images::run(&workspace),
        Task::GenerateProtos => protos::run(&workspace),
        Task::BenchScale { args } => bench_scale(&workspace, &args),
        Task::ScaleDensity { preset, out } => scale_density::run(&workspace, preset, out),
    }
}

/// `cargo run -p bench-scale --release -- <args>`, exiting with its status so
/// the bench's exit code (2: too few workloads served) reaches the caller.
fn bench_scale(workspace: &Path, args: &[String]) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["run", "-p", "bench-scale", "--release", "--"])
        .args(args)
        .current_dir(workspace)
        .status()
        .context("failed to run cargo run -p bench-scale")?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// Read and parse a TOML file, naming it in either error.
pub(crate) fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let contents = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))
}

/// Walk up from this crate's manifest dir to the workspace root (the
/// directory holding `Cargo.lock`). Works regardless of the directory
/// `cargo xtask` was invoked from.
fn workspace_dir() -> Result<PathBuf> {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        if dir.join("Cargo.lock").exists() {
            return Ok(dir);
        }
        if !dir.pop() {
            bail!("could not find workspace root (no Cargo.lock above the xtask crate)");
        }
    }
}

/// Which preview of the WASI component model a fixture targets. Drives the
/// `cargo` target triple and the post-build step: `P2` emits a component
/// directly, `P3` builds a core module that we wrap with the WASI reactor
/// adapter to produce a component.
#[derive(Copy, Clone)]
pub(crate) enum FixtureKind {
    P2,
    P3,
}

impl FixtureKind {
    pub(crate) fn target(self) -> &'static str {
        match self {
            FixtureKind::P2 => "wasm32-wasip2",
            FixtureKind::P3 => "wasm32-wasip1",
        }
    }
}

fn build_fixtures(workspace: &Path, names: &[String]) -> Result<()> {
    let fixtures_dir = workspace.join("crates/wash-runtime/tests/fixtures");
    let wasm_dir = workspace.join("crates/wash-runtime/tests/wasm");

    if !fixtures_dir.exists() {
        bail!("no fixtures dir found at {}", fixtures_dir.display());
    }
    fs::create_dir_all(&wasm_dir)
        .with_context(|| format!("failed to create {}", wasm_dir.display()))?;

    let known = |name: &str| P2_FIXTURES.contains(&name) || P3_FIXTURES.contains(&name);
    if let Some(unknown) = names.iter().find(|n| !known(n)) {
        bail!("unknown fixture {unknown}");
    }

    let wash = ensure_wash(workspace)?;

    let fixtures = P2_FIXTURES
        .iter()
        .map(|f| (*f, FixtureKind::P2))
        .chain(P3_FIXTURES.iter().map(|f| (*f, FixtureKind::P3)))
        .filter(|(f, _)| names.is_empty() || names.iter().any(|n| n == f));
    let mut count = 0;
    for (fixture, kind) in fixtures {
        build_and_stage(&wash, &fixtures_dir, &wasm_dir, fixture, kind)
            .with_context(|| format!("failed to build fixture {fixture}"))?;
        count += 1;
    }

    println!("staged {count} fixtures into {}", wasm_dir.display());
    Ok(())
}

/// The directory cargo builds into. A relative CARGO_TARGET_DIR is joined to
/// the workspace, as cargo resolves it when run there; an absolute value
/// replaces the base, matching cargo too.
pub(crate) fn target_dir(workspace: &Path) -> PathBuf {
    workspace.join(
        std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target")),
    )
}

/// Locate the `wash` binary. Fixtures build through `wash build`, which fetches
/// each fixture's WIT deps from its `wkg.toml` local file refs, runs its
/// `cargo build`, and wraps a wasip1 core module into a component. Build `wash`
/// if no compiled copy is present.
pub(crate) fn ensure_wash(workspace: &Path) -> Result<PathBuf> {
    // `cargo build -p wash` writes under CARGO_TARGET_DIR when the environment
    // sets one (the bench hosts point it outside the workspace so the cargo
    // cache survives `actions/checkout --clean`), and under `<workspace>/target`
    // otherwise. Resolve the binary against the same directory cargo uses, or
    // the built `wash` is looked for at a path nothing was written to.
    let target_dir = target_dir(workspace);
    for profile in ["release", "debug"] {
        let candidate = target_dir.join(profile).join("wash");
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    println!("building wash…");
    let status = Command::new("cargo")
        .args(["build", "-p", "wash"])
        .current_dir(workspace)
        .status()
        .context("failed to execute cargo build -p wash")?;
    if !status.success() {
        bail!("failed to build the wash binary");
    }
    Ok(target_dir.join("debug").join("wash"))
}

/// Build one fixture through `wash build` and stage the resulting component
/// under `tests/wasm/`.
fn build_and_stage(
    wash: &Path,
    fixtures_dir: &Path,
    wasm_dir: &Path,
    fixture: &str,
    kind: FixtureKind,
) -> Result<()> {
    let fixture_dir = fixtures_dir.join(fixture);
    if !fixture_dir.exists() {
        bail!("fixture directory {} does not exist", fixture_dir.display());
    }

    let status = Command::new(wash)
        .args(["-C", &fixture_dir.to_string_lossy(), "build"])
        // The bench hosts set a job-wide CARGO_TARGET_DIR; drop it so the nested
        // build lands in `fixtures_dir/target`, where staging looks below.
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .with_context(|| format!("failed to run wash build for {fixture}"))?;
    if !status.success() {
        bail!("wash build failed for {fixture}");
    }

    // cdylib crates emit the underscore name; bin crates emit the hyphenated
    // name. Try the cdylib name first, fall back to the bin name.
    let artifact_dir = fixtures_dir.join(format!("target/{}/release", kind.target()));
    let staged_name = format!("{}.wasm", fixture.replace('-', "_"));
    let cdylib = artifact_dir.join(&staged_name);
    let bin = artifact_dir.join(format!("{fixture}.wasm"));
    let built = if cdylib.exists() {
        cdylib
    } else if bin.exists() {
        bin
    } else {
        bail!(
            "no wasm artifact for fixture {fixture} in {}",
            artifact_dir.display()
        );
    };

    fs::copy(&built, wasm_dir.join(&staged_name))
        .with_context(|| format!("failed to stage {fixture}"))?;
    Ok(())
}
