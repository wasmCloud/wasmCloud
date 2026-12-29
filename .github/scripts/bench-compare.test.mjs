import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const scripts = fileURLToPath(new URL('../../scripts/bench/', import.meta.url));
const guests = ['http_handler_p2', 'http_handler_p3', 'svc_http_proxy', 'http_sleeper'];

function comparison(t) {
  const root = mkdtempSync(join(tmpdir(), 'bench-compare-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const repo = join(root, 'repo');
  const bin = join(root, 'bin');
  const data = join(root, 'comparison');
  const testHome = join(root, 'home');
  mkdirSync(join(repo, 'scripts/bench'), { recursive: true });
  mkdirSync(join(repo, 'xtask'));
  mkdirSync(bin);
  mkdirSync(join(testHome, '.cargo'), { recursive: true });
  writeFileSync(join(testHome, '.cargo/env'), '');
  const env = {
    ...process.env,
    HOME: testHome,
    PATH: `${bin}:${process.env.PATH}`,
    CARGO_TARGET_DIR: join(root, 'target'),
    CARGO_TARGET_WASM32_WASIP2_LINKER: join(bin, 'linker'),
    WASMCLOUD_BENCH_COMPARE_DIR: data,
    WASMCLOUD_BENCH_COMPARE_ITERS: '1',
    WASMCLOUD_BENCH_TOOLCHAIN: '',
    WASMCLOUD_BENCH_FIXTURES_REF: '',
    GITHUB_OUTPUT: join(root, 'output'),
    BENCH_TEST_RECORDS: join(root, 'records'),
    BENCH_TEST_RENDERER: join(bin, 'renderer'),
  };
  delete env.RUSTUP_TOOLCHAIN;
  delete env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER;
  const git = (...args) => {
    const result = spawnSync('git', args, { cwd: repo, env, encoding: 'utf8' });
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim();
  };
  git('init', '--quiet');
  git('config', 'user.name', 'Benchmark tests');
  git('config', 'user.email', 'benchmark@example.invalid');
  git('config', 'core.hooksPath', join(root, 'hooks'));
  copyFileSync(join(scripts, 'compare-bench.sh'), join(repo, 'scripts/bench/compare-bench.sh'));
  writeFileSync(join(repo, 'scripts/bench/run-bench.sh'), `#!/usr/bin/env bash
set -euo pipefail
cargo xtask build-fixtures
cargo bench
`, { mode: 0o755 });
  writeFileSync(join(repo, '.gitignore'), 'crates/wash-runtime/tests/wasm/\n');
  writeFileSync(join(repo, 'xtask/marker'), '');
  const commit = (label, compiler) => {
    writeFileSync(join(repo, 'label'), label);
    writeFileSync(join(repo, 'compiler'), compiler);
    git('add', '.');
    git('-c', 'commit.gpgsign=false', 'commit', '--quiet', '-m', label);
    return git('rev-parse', 'HEAD');
  };
  const a = commit('baseline', '1.96.0');
  git('tag', 'a');
  const b = commit('candidate', '1.100.0');
  git('tag', 'b');
  git('checkout', '--quiet', '-b', 'control');
  copyFileSync(join(scripts, 'run-bench.sh'), join(repo, 'scripts/bench/run-bench.sh'));
  const head = commit('control', '1.100.0');
  git('checkout', '--quiet', '--detach', 'a');
  git('rm', '--quiet', '-r', 'xtask');
  git('-c', 'commit.gpgsign=false', 'commit', '--quiet', '-m', 'before xtask');
  git('tag', 'old');
  git('checkout', '--quiet', 'control');

  writeFileSync(join(bin, 'mock'), `#!/usr/bin/env node
import { appendFileSync, existsSync, mkdirSync, readFileSync, realpathSync, symlinkSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { basename, join } from 'node:path';
const name = basename(process.argv[1]);
const args = process.argv.slice(2);
const guests = ${JSON.stringify(guests)};
const ref = () => execFileSync('git', ['rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
const record = (value) => appendFileSync(process.env.BENCH_TEST_RECORDS, JSON.stringify(value) + '\\n');
if (name === 'cargo' && args[0] === 'build' && args.includes('wash')) {
  record({ kind: 'wash', ref: ref(), target: process.env.CARGO_TARGET_DIR });
  const dir = join(process.env.CARGO_TARGET_DIR, 'debug');
  mkdirSync(dir, { recursive: true });
  if (!existsSync(join(dir, 'wash'))) symlinkSync(realpathSync(process.argv[1]), join(dir, 'wash'));
} else if (name === 'cargo' && args[0] === 'build') {
  console.log(JSON.stringify({ reason: 'compiler-artifact', target: { name: 'bench-tools', kind: ['bin'] }, executable: process.env.BENCH_TEST_RENDERER }));
} else if (name === 'cargo' && args[0] === 'xtask' && args.includes('--help')) {
  console.log(process.env.BENCH_TEST_OLD_XTASK ? 'Usage: xtask build-fixtures' : 'Arguments: [NAMES]...');
} else if (name === 'cargo' && args[0] === 'xtask') {
  if (process.env.BENCH_TEST_FAIL_FIXTURES) {
    process.exitCode = 19;
  } else {
    record({ kind: 'fixtures', ref: ref() });
    mkdirSync('crates/wash-runtime/tests/wasm', { recursive: true });
    for (const guest of guests) writeFileSync('crates/wash-runtime/tests/wasm/' + guest + '.wasm', ref());
  }
} else if (name === 'cargo' && args[0] === 'bench') {
  const binaries = guests.map((guest) => readFileSync('crates/wash-runtime/tests/wasm/' + guest + '.wasm', 'utf8'));
  record({ kind: 'bench', ref: ref(), compiler: process.env.RUSTUP_TOOLCHAIN || readFileSync('compiler', 'utf8'), binaries,
    runner: process.env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER,
    samples: process.env.BENCH_TEST_CAPTURE_SAMPLES ? process.env.WASMCLOUD_BENCH_SAMPLES : undefined,
  });
  if (process.env.BENCH_TEST_REBUILD_GUESTS) writeFileSync('crates/wash-runtime/tests/wasm/' + guests[0] + '.wasm', 'rebuilt');
  if (args.some((arg) => arg.startsWith('gungraun'))) {
    const records = readFileSync(process.env.BENCH_TEST_RECORDS, 'utf8').trim().split('\\n').map(JSON.parse);
    const sample = records.filter((record) => record.kind === 'bench').length;
    if (sample === Number(process.env.BENCH_TEST_FAIL_SAMPLE)) {
      process.exitCode = 17;
    } else {
      const dir = join(process.env.CARGO_TARGET_DIR, 'gungraun/pkg/bench/service/hot_service_batch32.direct');
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, 'callgrind.out'), 'events: Ir\\ntotals: ' + (sample * 3200) + '\\n');
    }
  } else {
    mkdirSync(join(process.env.CARGO_TARGET_DIR, 'criterion'), { recursive: true });
  }
} else if (name === 'renderer') {
  writeFileSync(join(process.env.WASMCLOUD_BENCH_COMPARE_DIR, 'delta.md'), 'comparison\\n');
} else if (name === 'sha256sum') {
  for (const file of args) console.log(createHash('sha256').update(readFileSync(file)).digest('hex') + '  ' + file);
} else if (name === 'rustc') {
  console.log(args.includes('host-tuple') ? 'x86_64-unknown-linux-gnu' : 'rustc ' + (process.env.RUSTUP_TOOLCHAIN || readFileSync('compiler', 'utf8')));
} else if (name === 'rustup') {
  record({ kind: 'rustup', args });
} else if (name === 'wash') {
  console.log('wash test');
} else if (name === 'nproc') {
  console.log('5');
} else if (name === 'awk' || name === 'linker' || name === 'gungraun-runner') {
  console.log(args.includes('Cargo.lock') || args[0]?.includes('$NF') || name === 'gungraun-runner' ? '0.20.0' : 'test tool');
} else if (name === 'taskset') {
  record({ kind: 'affinity', args });
  execFileSync(args[2], args.slice(3), { stdio: 'inherit' });
} else {
  throw new Error('unexpected tool: ' + name + ' ' + args.join(' '));
}
`, { mode: 0o755 });
  for (const name of ['cargo', 'renderer', 'rustc', 'rustup', 'nproc', 'awk', 'linker', 'sha256sum', 'taskset', 'gungraun-runner']) {
    symlinkSync(join(bin, 'mock'), join(bin, name));
  }
  return {
    a, b, head, git, data,
    repo, target: env.CARGO_TARGET_DIR,
    runBench(bench, extra = {}) {
      return spawnSync('bash', ['scripts/bench/run-bench.sh', bench], {
        cwd: repo, env: { ...env, ...extra }, encoding: 'utf8',
      });
    },
    run(extra = {}, bench = 'http_invoke', refA = 'a', refB = 'b') {
      return spawnSync('bash', ['scripts/bench/compare-bench.sh', bench, refA, refB], {
        cwd: repo, env: { ...env, ...extra }, encoding: 'utf8',
      });
    },
    records() {
      if (!existsSync(env.BENCH_TEST_RECORDS)) return [];
      return readFileSync(env.BENCH_TEST_RECORDS, 'utf8').trim().split('\n').map(JSON.parse);
    },
  };
}

test('holds compiler and guest bytes constant across refs with older runners', (t) => {
  const c = comparison(t);
  const result = c.run({ WASMCLOUD_BENCH_TOOLCHAIN: '1.100.0', WASMCLOUD_BENCH_FIXTURES_REF: 'a' });
  assert.equal(result.status, 0, result.stderr);
  const records = c.records();
  assert.equal(records.filter((r) => r.kind === 'fixtures').length, 1);
  assert.deepEqual(records.filter((r) => r.kind === 'bench'), [c.a, c.b].map((ref) => ({
    kind: 'bench', ref, compiler: '1.100.0', binaries: guests.map(() => c.a),
  })));
  const summary = readFileSync(join(c.data, 'delta.md'), 'utf8');
  assert.match(summary, /Common Rust toolchain: `1\.100\.0`/);
  assert.ok(summary.includes(c.a));
  assert.equal(c.git('symbolic-ref', '--short', 'HEAD'), 'control');
  assert.equal(c.git('rev-parse', 'HEAD'), c.head);
  const ordinary = c.run();
  assert.equal(ordinary.status, 0, ordinary.stderr);
  assert.doesNotMatch(readFileSync(join(c.data, 'delta.md'), 'utf8'), /Common Rust toolchain|Guest fixture source/);
});

test('pins only instruction benchmark execution through Cargo, leaving builds unpinned', (t) => {
  const c = comparison(t);
  const result = c.runBench('gungraun', { WASMCLOUD_BENCH_ISOLATED_CPU: '3' });
  assert.equal(result.status, 0, result.stdout + result.stderr);
  const records = c.records();
  assert.equal(records.filter((record) => record.kind === 'fixtures').length, 1);
  assert.equal(records.some((record) => record.kind === 'affinity'), false);
  assert.equal(records.find((record) => record.kind === 'bench').runner, 'taskset -c 3');
});

test('leaves wall-clock benchmarks without a CPU runner', (t) => {
  const c = comparison(t);
  const result = c.runBench('http_invoke');
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.equal(c.records().find((record) => record.kind === 'bench').runner, undefined);
  assert.equal(c.records().filter((record) => record.kind === 'bench').length, 1);
});

test('keeps three independent instruction profiles for aggregation', (t) => {
  const c = comparison(t);
  const result = c.runBench('gungraun');
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.equal(c.records().filter((record) => record.kind === 'bench').length, 3);
  for (const sample of [1, 2, 3]) {
    const path = join(c.target, 'gungraun', `sample-${sample}`, 'pkg/bench/service/hot_service_batch32.direct/callgrind.out');
    assert.match(readFileSync(path, 'utf8'), new RegExp(`totals: ${sample * 3200}`));
  }
});

test('preserves completed profiles and fails when a later sample fails', (t) => {
  const c = comparison(t);
  const result = c.runBench('gungraun', { BENCH_TEST_FAIL_SAMPLE: '2' });
  assert.equal(result.status, 17, result.stdout + result.stderr);
  assert.equal(c.records().filter((record) => record.kind === 'bench').length, 2);
  assert.equal(existsSync(join(c.target, 'gungraun/sample-1')), true);
  assert.equal(existsSync(join(c.target, 'gungraun/sample-2')), false);
});

test('instruction comparisons interleave three single-process samples per side', (t) => {
  const c = comparison(t);
  const result = c.run({ WASMCLOUD_BENCH_COMPARE_ITERS: '', BENCH_TEST_CAPTURE_SAMPLES: '1' }, 'gungraun');
  assert.equal(result.status, 0, result.stdout + result.stderr);
  const benches = c.records().filter((record) => record.kind === 'bench');
  assert.deepEqual(benches.map((record) => record.ref), [c.a, c.b, c.a, c.b, c.a, c.b]);
  assert.ok(benches.every((record) => record.samples === '1'));
});

test('rejects invalid sample and iteration counts before running a benchmark', (t) => {
  const c = comparison(t);
  for (const value of ['0', '-1', 'invalid']) {
    const samples = c.runBench('gungraun', { WASMCLOUD_BENCH_SAMPLES: value });
    assert.notEqual(samples.status, 0, value);
    assert.match(samples.stderr, /WASMCLOUD_BENCH_SAMPLES must be a positive integer/, value);
    const iterations = c.run({ WASMCLOUD_BENCH_COMPARE_ITERS: value }, 'gungraun');
    assert.notEqual(iterations.status, 0, value);
    assert.match(iterations.stderr, /WASMCLOUD_BENCH_COMPARE_ITERS must be a positive integer/, value);
  }
  assert.deepEqual(c.records().filter((record) => record.kind === 'bench'), []);
});

test('keeps per-ref compilers and guests when no controls are selected', (t) => {
  const c = comparison(t);
  const result = c.run();
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(c.records().filter((r) => r.kind === 'bench'), [
    { kind: 'bench', ref: c.a, compiler: '1.96.0', binaries: guests.map(() => c.a) },
    { kind: 'bench', ref: c.b, compiler: '1.100.0', binaries: guests.map(() => c.b) },
  ]);
});

test('restores the original branch when preparing shared fixtures fails', (t) => {
  const c = comparison(t);
  const result = c.run({ WASMCLOUD_BENCH_FIXTURES_REF: 'a', BENCH_TEST_FAIL_FIXTURES: '1' });
  assert.equal(result.status, 19, result.stderr);
  assert.equal(c.git('symbolic-ref', '--short', 'HEAD'), 'control');
  assert.equal(c.git('rev-parse', 'HEAD'), c.head);
});

test('installs the wasm targets for a common toolchain', (t) => {
  const c = comparison(t);
  const result = c.run({ WASMCLOUD_BENCH_TOOLCHAIN: '1.96.0' });
  assert.equal(result.status, 0, result.stderr);
  const [install] = c.records().filter((r) => r.kind === 'rustup');
  assert.deepEqual(install.args.slice(0, 3), ['toolchain', 'install', '1.96.0']);
  for (const target of ['wasm32-unknown-unknown', 'wasm32-wasip1', 'wasm32-wasip2']) {
    assert.ok(install.args.includes(target), target);
  }
});

test('builds wash from the fixtures ref in its own target dir and records it', (t) => {
  const c = comparison(t);
  const result = c.run({ WASMCLOUD_BENCH_FIXTURES_REF: 'a' });
  assert.equal(result.status, 0, result.stderr);
  const [wash] = c.records().filter((r) => r.kind === 'wash');
  assert.equal(wash.ref, c.a);
  assert.match(wash.target, /bench-fixtures$/);
  assert.match(readFileSync(join(c.data, 'delta.md'), 'utf8'), /Guest fixture wash: `wash test`/);
});

test('refuses a fixtures ref whose xtask cannot select fixtures', (t) => {
  const c = comparison(t);
  const result = c.run({ WASMCLOUD_BENCH_FIXTURES_REF: 'a', BENCH_TEST_OLD_XTASK: '1' });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /includes 711e2e441/);
  assert.equal(c.git('rev-parse', 'HEAD'), c.head);
});

test('refuses shared fixtures for a measured ref without the xtask crate', (t) => {
  const c = comparison(t);
  const result = c.run({ WASMCLOUD_BENCH_FIXTURES_REF: 'b' }, 'http_invoke', 'old', 'b');
  assert.equal(result.status, 1);
  assert.match(result.stderr, /predates it/);
  assert.equal(existsSync(join(c.data, 'a/iter-1')), false);
});

test('fails when a measured ref rebuilds the shared guests during the bench', (t) => {
  const c = comparison(t);
  const result = c.run({ WASMCLOUD_BENCH_FIXTURES_REF: 'a', BENCH_TEST_REBUILD_GUESTS: '1' });
  assert.notEqual(result.status, 0);
  assert.match(result.stdout + result.stderr, /changed during cargo bench/);
  assert.equal(c.git('symbolic-ref', '--short', 'HEAD'), 'control');
});

test('leaves local edits alone when validation fails before any checkout', (t) => {
  const c = comparison(t);
  writeFileSync(join(c.repo, 'label'), 'local edit');
  const result = c.run({ WASMCLOUD_BENCH_FIXTURES_REF: 'a' }, 'ids');
  assert.equal(result.status, 1);
  assert.match(result.stderr, /unsupported for ids/);
  assert.equal(readFileSync(join(c.repo, 'label'), 'utf8'), 'local edit');
});
