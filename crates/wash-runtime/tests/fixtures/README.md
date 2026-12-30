# wash-runtime test fixtures

WebAssembly components used by the `wash-runtime` integration tests and
benchmarks. Each subdirectory is a small Rust crate compiled to a wasm
component; the tests load the compiled output from `../wasm/` via
`include_bytes!` (and a few runtime reads).

`shared/` is the exception: it holds source that several fixtures include with
`#[path]`, such as `make_response` for the ones that serve HTTP.

This directory is its **own** Cargo workspace (see `Cargo.toml` here),
separate from the top-level workspace, so the fixtures can target
`wasm32-wasip2` / `wasm32-wasip1` without dragging those targets into the
host crates.

## Building

Fixtures are built by the `xtask` task runner, **not** by a build script:

```bash
# from the repo root
cargo xtask build-fixtures
```

This compiles every fixture, componentizes the P3 (`wasm32-wasip1`) core
modules with the WASI reactor adapter, and stages the results into
`../wasm/*.wasm` (which is gitignored). Run it once before
`cargo test`/`cargo bench` for `wash-runtime`, and again whenever you change
a fixture's source or WIT.

Fixtures are built by `xtask` rather than a build script so that `cargo test`
doesn't trigger nested `cargo build` invocations (the "cargo building cargo"
problem); the `wash-runtime` build script stays pure-Rust proto codegen. The
build logic lives in `/xtask/src/main.rs`, and the list of fixtures in
`/xtask/src/fixtures.rs`.

## Checking WIT without a registry

```bash
cargo xtask check-fixture-wit
```

This resolves the WIT of every fixture `wash build` fetches for, using only
the local `path` overrides in its `wkg.toml`, so a dependency that would
silently come from a registry fails here instead. The checker reads WIT
in memory and honors both package and namespace overrides. It uses the
same project config filename precedence as wash and skips fixtures with
`wit.skip_fetch`. For fixtures that fetch dependencies, put local overrides in
`wkg.toml`. The checker rejects `wit.sources` for those fixtures.

## Adding a fixture

Prefer WAT assembled in the test with `wat::parse_str`, and add a fixture only when the test needs
a compiled guest. [CONTRIBUTING.md](../../../../CONTRIBUTING.md#guest-components-prefer-wat-over-a-fixture-build)
says when each one fits.

1. Create a new crate directory here with its `Cargo.toml`, `src/`, and (if
   it imports wasi interfaces) a `wit/` world.
2. Add it to the `members` list in this directory's `Cargo.toml`.
3. Add its package name to `P2_FIXTURES` or `P3_FIXTURES` in
   `/xtask/src/fixtures.rs`.

Shared WIT dependencies live in `p2-wit-deps/` and `p3-wit-deps/`; `xtask`
copies them into each fixture's `wit/deps/` at build time.
