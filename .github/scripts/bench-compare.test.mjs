import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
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

  writeFileSync(join(bin, 'mock'), `#!/usr/bin/env node
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { basename, join } from 'node:path';
const name = basename(process.argv[1]);
const args = process.argv.slice(2);
const guests = ${JSON.stringify(guests)};
const ref = () => execFileSync('git', ['rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
const record = (value) => appendFileSync(process.env.BENCH_TEST_RECORDS, JSON.stringify(value) + '\\n');
if (name === 'cargo' && args[0] === 'build') {
  console.log(JSON.stringify({ reason: 'compiler-artifact', target: { name: 'bench-tools', kind: ['bin'] }, executable: process.env.BENCH_TEST_RENDERER }));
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
  record({ kind: 'bench', ref: ref(), compiler: process.env.RUSTUP_TOOLCHAIN || readFileSync('compiler', 'utf8'), binaries });
  mkdirSync(join(process.env.CARGO_TARGET_DIR, 'criterion'), { recursive: true });
} else if (name === 'renderer') {
  writeFileSync(join(process.env.WASMCLOUD_BENCH_COMPARE_DIR, 'delta.md'), 'comparison\\n');
} else if (name === 'sha256sum') {
  for (const file of args) console.log(createHash('sha256').update(readFileSync(file)).digest('hex') + '  ' + file);
} else if (name === 'rustc') {
  console.log('rustc ' + (process.env.RUSTUP_TOOLCHAIN || readFileSync('compiler', 'utf8')));
} else if (name === 'nproc') {
  console.log('5');
} else if (name === 'awk' || name === 'linker') {
  console.log('test tool');
} else {
  throw new Error('unexpected tool: ' + name + ' ' + args.join(' '));
}
`, { mode: 0o755 });
  for (const name of ['cargo', 'renderer', 'rustc', 'nproc', 'awk', 'linker', 'sha256sum']) {
    symlinkSync(join(bin, 'mock'), join(bin, name));
  }
  return {
    a, b, head, git, data,
    run(extra = {}) {
      return spawnSync('bash', ['scripts/bench/compare-bench.sh', 'http_invoke', 'a', 'b'], {
        cwd: repo, env: { ...env, ...extra }, encoding: 'utf8',
      });
    },
    records() {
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
