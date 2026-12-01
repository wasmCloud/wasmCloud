import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import test from 'node:test';

const train = readFileSync(new URL('../workflows/release-train.yml', import.meta.url), 'utf8');
const crates = readFileSync(new URL('../workflows/wash-runtime.yml', import.meta.url), 'utf8');

function job(workflow, name) {
  const body = workflow.split(`\n  ${name}:\n`)[1];
  assert.ok(body, `missing job ${name}`);
  return body.split(/\n  [\w-]+:\n/)[0];
}

function script(body, name) {
  const step = body.split(`      - name: ${name}\n`)[1]?.split(/\n      - name:/)[0];
  assert.ok(step, `missing step ${name}`);
  const command = step.match(/        run: (?:\|\n([\s\S]*)|([^\n]+))/);
  assert.ok(command, `missing command for ${name}`);
  return command[1] ? command[1].split('\n').map((line) => line.slice(10)).join('\n') : command[2];
}

function readOnly(body) {
  assert.match(body, /    permissions:\n      contents: read\n    (?!  )/);
  assert.match(body, /persist-credentials: false/);
  assert.doesNotMatch(body, /persist-credentials: true|id-token:|environment:|secrets\./);
  assert.doesNotMatch(body, /uses: .*cache|uses: \$\/\.github\/actions\/setup-rust|octo-sts\/action/);
}

test('package verification cannot request publishing credentials or restore a cache', () => {
  const build = job(crates, 'package');
  readOnly(build);
  assert.equal(script(build, 'Package and verify crates'), 'cargo package --locked -p wash-runtime -p wash');
  assert.doesNotMatch(build, /--no-verify/);

  const publish = job(crates, 'publish');
  assert.match(publish, /    needs: package\n/);
  assert.match(publish, /    environment: release\n/);
  assert.match(publish, /      id-token: write\n/);
  assert.doesNotMatch(publish, /continue-on-error:|always\(\)|download-artifact|uses: .*cache|uses: \$\/\.github\/actions\/setup-rust/);
  assert.match(publish, /persist-credentials: false/);
});

test('fresh runners explicitly install the pinned toolchain without compiling tools', () => {
  for (const [workflow, names] of [[crates, ['package', 'publish']], [train, ['prepare', 'verify-packages']]]) {
    for (const name of names) {
      assert.equal(script(job(workflow, name), 'Setup Rust'), 'rustup toolchain install');
    }
  }
});

test('the train verifies the prepared version before minting its app token', () => {
  const prepare = job(train, 'prepare');
  const verify = job(train, 'verify-packages');
  const release = job(train, 'release');
  readOnly(prepare);
  readOnly(verify);
  assert.match(prepare, /github\.ref == 'refs\/heads\/main'/);
  assert.match(verify, /    needs: prepare\n/);
  assert.match(release, /    needs:\n      - prepare\n      - verify-packages\n/);
  assert.doesNotMatch(release.split('    steps:')[0], /continue-on-error:|always\(\)/);
  assert.doesNotMatch(release, /cargo (?:publish|package|build|test|install)|actions\/setup-rust/);
  assert.match(script(verify, 'Validate crates.io publish manifests (dry-run)'), /cargo publish --dry-run --allow-dirty --locked -p wash-runtime -p wash/);

  // Both consumers must use the original artifact, never files from the build runner.
  assert.match(prepare, /artifact-id: \$\{\{ steps\.changes\.outputs\.artifact-id \}\}/);
  assert.match(prepare, /id: changes\n        uses: actions\/upload-artifact@/);
  assert.doesNotMatch(verify, /upload-artifact/);
  for (const consumer of [verify, release]) {
    assert.match(consumer, /ref: \$\{\{ github\.sha \}\}/);
    assert.match(consumer, /artifact-ids: \$\{\{ needs\.prepare\.outputs\.artifact-id \}\}/);
    assert.equal(script(consumer, 'Apply prepared release changes'), 'git apply --index "${RUNNER_TEMP}/release-changes/release.patch"');
  }
});

for (const unpublished of ['wash-runtime wash', 'wash', '']) {
  test(`publish skips compilation and preserves dependency order (${unpublished || 'nothing to publish'})`, () => {
    const root = mkdtempSync(join(tmpdir(), 'release-crates-'));
    try {
      const cargo = join(root, 'cargo');
      const log = join(root, 'cargo.jsonl');
      writeFileSync(cargo, `#!/usr/bin/env node
import { appendFileSync } from 'node:fs';
appendFileSync(process.env.CARGO_CALLS, JSON.stringify(process.argv.slice(2)) + '\\n');
`);
      chmodSync(cargo, 0o755);
      writeFileSync(log, '');
      const result = spawnSync('bash', ['-c', script(job(crates, 'publish'), 'Publish to crates.io')], {
        encoding: 'utf8',
        env: { ...process.env, PATH: `${root}${delimiter}${process.env.PATH}`, CRATES: unpublished, CARGO_CALLS: log },
      });
      assert.equal(result.status, 0, result.stderr);
      const calls = readFileSync(log, 'utf8').trim().split('\n').filter(Boolean).map((line) => JSON.parse(line));
      assert.deepEqual(calls, unpublished.split(' ').filter(Boolean).map((crate) => [
        'publish', '--no-verify', '--locked', '-p', crate,
      ]));
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });
}
