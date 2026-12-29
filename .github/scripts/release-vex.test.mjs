import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

import { checkVex } from './check-vex.mjs';
import { ociPurl, releaseProducts } from './lib/vex.mjs';
import { carriedSummary, carryVex, publishedVex } from './release-vex.mjs';

const ADVISORY = 'RUSTSEC-2026-0001';
const BINARY = 'wash-x86_64-unknown-linux-gnu';
const ARTIFACTS = [BINARY, 'wash-x86_64-pc-windows-msvc.zip'];
const DEPENDENCY = 'pkg:cargo/zstd@0.13.3';
const NOW = '2026-11-05T00:00:00Z';
const WASH = 'ghcr.io/wasmcloud/wash';
const RELEASE = { repo: 'wasmCloud/wasmCloud', created: NOW };

function document(version = '2.0.0') {
  return {
    '@context': 'https://openvex.dev/ns/v0.2.0',
    '@id': 'https://example.org/vex.json',
    author: 'https://example.org/security',
    timestamp: '2026-11-04T20:20:55Z',
    version: 1,
    statements: [{
      vulnerability: { name: ADVISORY, '@id': 'https://example.org/advisory' },
      products: releaseProducts(version, ARTIFACTS).map((id) => ({ '@id': id, subcomponents: [{ '@id': DEPENDENCY }] })),
      status: 'not_affected',
      justification: 'vulnerable_code_not_in_execute_path',
      impact_statement: 'The build disables the feature containing the affected API.',
      status_notes: 'Assessed source and feature graph.',
    }],
  };
}

function lock(entries = { zstd: ['0.13.3'] }) {
  return new Map(Object.entries(entries).map(([name, versions]) => [name, new Set(versions)]));
}

test('moves every statement to the next release', () => {
  const { doc, carried } = carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock(), NOW, [ADVISORY]);
  checkVex(doc, [ADVISORY], '2.0.1', ARTIFACTS);
  assert.throws(() => checkVex(doc, [ADVISORY], '2.0.0', ARTIFACTS), /lacks release product/);
  assert.deepEqual(doc.statements[0].products, document('2.0.1').statements[0].products);
  assert.deepEqual(carried.map((c) => c.name), [ADVISORY]);
  assert.equal(doc.version, 2);
  assert.equal(doc.last_updated, NOW, [ADVISORY]);
});

test('a release candidate carries to its final release', () => {
  const { doc } = carryVex(document('2.1.0-rc.1'), '2.1.0-rc.1', '2.1.0', ARTIFACTS, lock(), NOW, [ADVISORY]);
  checkVex(doc, [ADVISORY], '2.1.0', ARTIFACTS);
});

test('a moved dependency refuses to carry its assessment', () => {
  for (const entries of [{ zstd: ['0.13.4'] }, {}]) {
    assert.throws(
      () => carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock(entries), NOW, [ADVISORY]),
      /reassess before releasing 2\.0\.1:\nRUSTSEC-2026-0001 was assessed against pkg:cargo\/zstd@0\.13\.3/,
    );
  }
});

test('a dependency locked at several versions still carries', () => {
  carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock({ zstd: ['0.12.0', '0.13.3'] }), NOW, [ADVISORY]);
});

test('a statement without the prior release needs a hand assessment', () => {
  const doc = document();
  doc.statements[0].products.pop();
  assert.throws(() => carryVex(doc, '2.0.0', '2.0.1', ARTIFACTS, lock(), NOW, [ADVISORY]), /lacks release product .*assess it by hand/);
});

test('a statement already assessed for the next release is kept as written', () => {
  const doc = document();
  doc.statements[0].products.push(...document('2.0.1').statements[0].products);
  doc.statements[0].status_notes = 'Reassessed for 2.0.1.';
  const { doc: next, carried } = carryVex(doc, '2.0.0', '2.0.1', ARTIFACTS, lock(), NOW, [ADVISORY]);
  assert.deepEqual(next, doc);
  assert.deepEqual(carried, []);
});

test('summarizes carried statements for the release PR', () => {
  assert.equal(carriedSummary([], '2.0.0', '2.0.1'), '');
  const summary = carriedSummary(carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock(), NOW, [ADVISORY]).carried, '2.0.0', '2.0.1');
  assert.match(summary, /carried from v2\.0\.0 to v2\.0\.1/);
  assert.match(summary, /- `RUSTSEC-2026-0001`: not_affected \(`vulnerable_code_not_in_execute_path`\)/);
});

test('an advisory no longer ignored after a dependency update becomes fixed', () => {
  const { doc, carried } = carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock({ zstd: ['0.13.4'] }), NOW, []);
  checkVex(doc, [], '2.0.1', ARTIFACTS);
  const [statement] = doc.statements;
  assert.equal(statement.status, 'fixed');
  assert.equal(statement.justification, undefined);
  assert.equal(statement.impact_statement, undefined);
  assert.match(statement.status_notes, /Fixed in v2\.0\.1 .*zstd@0\.13\.4/);
  assert.deepEqual(statement.products, releaseProducts('2.0.1', ARTIFACTS)
    .map((id) => ({ '@id': id, subcomponents: [{ '@id': 'pkg:cargo/zstd@0.13.4' }] })));
  assert.deepEqual(carried, [{ name: ADVISORY, status: 'fixed' }]);
  assert.match(carriedSummary(carried, '2.0.0', '2.0.1'), /- `RUSTSEC-2026-0001`: fixed$/m);
});

test('a dependency the lock dropped is fixed with no subcomponents', () => {
  const { doc } = carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock({}), NOW, []);
  assert.equal(doc.statements[0].status, 'fixed');
  assert.deepEqual(doc.statements[0].products, releaseProducts('2.0.1', ARTIFACTS).map((id) => ({ '@id': id })));
});

test('removing an ignore without the update refuses to carry', () => {
  assert.throws(
    () => carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock(), NOW, []),
    /RUSTSEC-2026-0001 is no longer ignored .* still has pkg:cargo\/zstd@0\.13\.3/,
  );
});

test('the only statement left carries as fixed with the versions the release ships', () => {
  const fixed = carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock({ zstd: ['0.13.4'] }), NOW, []).doc;
  const { doc } = carryVex(fixed, '2.0.1', '2.0.2', ARTIFACTS, lock({ zstd: ['0.13.5'] }), NOW, []);
  checkVex(doc, [], '2.0.2', ARTIFACTS);
  assert.equal(doc.statements[0].status, 'fixed');
  assert.deepEqual(doc.statements[0].products, releaseProducts('2.0.2', ARTIFACTS)
    .map((id) => ({ '@id': id, subcomponents: [{ '@id': 'pkg:cargo/zstd@0.13.5' }] })));
  assert.match(doc.statements[0].status_notes, /Fixed in v2\.0\.1 /);
  assert.match(doc.statements[0].status_notes, /the v2\.0\.1 Cargo\.lock has zstd@0\.13\.4\./);
  assert.doesNotMatch(doc.statements[0].status_notes, /Cargo\.lock now has/);
});

test('a carried fix whose dependency left the lock keeps explicitly historical notes', () => {
  const fixed = carryVex(document(), '2.0.0', '2.0.1', ARTIFACTS, lock({ zstd: ['0.13.4'] }), NOW, []).doc;
  const { doc } = carryVex(fixed, '2.0.1', '2.0.2', ARTIFACTS, lock({}), NOW, []);
  checkVex(doc, [], '2.0.2', ARTIFACTS);
  assert.deepEqual(doc.statements[0].products, releaseProducts('2.0.2', ARTIFACTS).map((id) => ({ '@id': id })));
  assert.match(doc.statements[0].status_notes, /the v2\.0\.1 Cargo\.lock has zstd@0\.13\.4\./);
});

test('a fixed statement is dropped from the release after the one that published it', () => {
  const doc = document();
  const active = structuredClone(doc.statements[0]);
  active.vulnerability.name = 'RUSTSEC-2026-0002';
  for (const product of active.products) product.subcomponents = [{ '@id': 'pkg:cargo/other@1.0.0' }];
  doc.statements.push(active);
  const locked = lock({ zstd: ['0.13.4'], other: ['1.0.0'] });
  const ignored = ['RUSTSEC-2026-0002'];

  const first = carryVex(doc, '2.0.0', '2.0.1', ARTIFACTS, locked, NOW, ignored);
  assert.deepEqual(first.carried.map(({ name, status }) => [name, status]), [[ADVISORY, 'fixed'], ['RUSTSEC-2026-0002', 'not_affected']]);
  assert.deepEqual(first.dropped, []);

  const second = carryVex(first.doc, '2.0.1', '2.0.2', ARTIFACTS, locked, NOW, ignored);
  checkVex(second.doc, ignored, '2.0.2', ARTIFACTS);
  assert.deepEqual(second.doc.statements.map((s) => s.vulnerability.name), ignored);
  assert.deepEqual(second.dropped, [ADVISORY]);
  const summary = carriedSummary(second.carried, '2.0.1', '2.0.2', second.dropped);
  assert.doesNotMatch(summary, /- `RUSTSEC-2026-0001`/);
  assert.match(summary, /already published as fixed: `RUSTSEC-2026-0001`\./);

  const third = carryVex(second.doc, '2.0.2', '2.0.3', ARTIFACTS, locked, NOW, ignored);
  assert.doesNotMatch(carriedSummary(third.carried, '2.0.2', '2.0.3', third.dropped), /RUSTSEC-2026-0001/);
});

test('a fix recorded in a release candidate reaches the final release', () => {
  const doc = document('2.1.0-rc.1');
  const active = structuredClone(doc.statements[0]);
  active.vulnerability.name = 'RUSTSEC-2026-0002';
  doc.statements[0].status = 'fixed';
  doc.statements.push(active);
  const next = carryVex(doc, '2.1.0-rc.1', '2.1.0', ARTIFACTS, lock(), NOW, ['RUSTSEC-2026-0002']);
  checkVex(next.doc, ['RUSTSEC-2026-0002'], '2.1.0', ARTIFACTS);
  assert.deepEqual(next.doc.statements.map((s) => s.status), ['fixed', 'not_affected']);
  assert.deepEqual(next.dropped, []);
});

// The images a release promotes, as `--publish` reads them from the plan.
function images(version) {
  return [
    { image: WASH, tag: version, digests: ['sha256:index', 'sha256:amd64', 'sha256:arm64'] },
    { image: WASH, tag: `${version}-all-features`, digests: ['sha256:all-features'] },
    { image: 'ghcr.io/wasmcloud/runtime-gateway', tag: version, digests: ['sha256:gateway'] },
  ];
}

test('the published copy also names each wash image by its digests', () => {
  const doc = document('2.0.1');
  const published = publishedVex(doc, '2.0.1', ARTIFACTS, images('2.0.1'), RELEASE);
  checkVex(published, [ADVISORY], '2.0.1', ARTIFACTS);
  assert.deepEqual(doc, document('2.0.1'));
  const product = (id) => ({ '@id': id, subcomponents: [{ '@id': DEPENDENCY }] });
  assert.deepEqual(published.statements[0].products, [
    product(`pkg:github/wasmcloud/wasmcloud@v2.0.1?file_name=${BINARY}`),
    product('pkg:github/wasmcloud/wasmcloud@v2.0.1?file_name=wash-x86_64-pc-windows-msvc.zip'),
    product('pkg:oci/wash@2.0.1?repository_url=ghcr.io%2Fwasmcloud%2Fwash'),
    product('pkg:oci/wash@sha256%3Aindex?repository_url=ghcr.io%2Fwasmcloud%2Fwash'),
    product('pkg:oci/wash@sha256%3Aamd64?repository_url=ghcr.io%2Fwasmcloud%2Fwash'),
    product('pkg:oci/wash@sha256%3Aarm64?repository_url=ghcr.io%2Fwasmcloud%2Fwash'),
    product('pkg:oci/wash@2.0.1-all-features?repository_url=ghcr.io%2Fwasmcloud%2Fwash'),
    product('pkg:oci/wash@sha256%3Aall-features?repository_url=ghcr.io%2Fwasmcloud%2Fwash'),
  ]);
});

test('published documents have release identities and preserve assessment times', () => {
  const doc = document('2.0.1');
  doc.version = 8;
  doc.last_updated = '2026-11-04T21:00:00Z';
  const explicit = structuredClone(doc.statements[0]);
  explicit.vulnerability.name = 'RUSTSEC-2026-0002';
  explicit.timestamp = '2026-11-04T19:00:00Z';
  doc.statements.push(explicit);
  const original = structuredClone(doc);

  const published = publishedVex(doc, '2.0.1', ARTIFACTS, images('2.0.1'), RELEASE);
  assert.equal(published['@id'], 'https://github.com/wasmCloud/wasmCloud/releases/download/v2.0.1/wasmcloud.openvex.json');
  assert.equal(published.version, 1);
  assert.equal(published.timestamp, NOW);
  assert.equal(published.last_updated, NOW);
  assert.equal(published.statements[0].timestamp, doc.timestamp);
  assert.equal(published.statements[1].timestamp, explicit.timestamp);
  assert.deepEqual(doc, original);
  assert.deepEqual(publishedVex(doc, '2.0.1', ARTIFACTS, images('2.0.1'), RELEASE), published);

  const later = publishedVex(document('2.0.2'), '2.0.2', ARTIFACTS, images('2.0.2'), RELEASE);
  assert.notEqual(later['@id'], published['@id']);
  assert.equal(later.version, 1);
});

test('a digest product already in the statement is kept as written', () => {
  const doc = document('2.0.1');
  const written = { '@id': ociPurl(WASH, 'sha256:amd64'), subcomponents: [{ '@id': 'pkg:cargo/zstd@0.13.2' }] };
  doc.statements[0].products.push(written);
  const products = publishedVex(doc, '2.0.1', ARTIFACTS, images('2.0.1'), RELEASE).statements[0].products;
  assert.deepEqual(products.filter((product) => product['@id'] === written['@id']), [written]);
});

test('a digest product copies its tag product, and earlier releases gain none', () => {
  const doc = document('2.0.1');
  const earlier = { '@id': ociPurl(WASH, '2.0.0'), subcomponents: [{ '@id': DEPENDENCY }] };
  doc.statements[0].products = [earlier, ...releaseProducts('2.0.1', ARTIFACTS).map((id) => ({ '@id': id }))];
  const [first, second, ...rest] = publishedVex(doc, '2.0.1', ARTIFACTS, images('2.0.1'), RELEASE).statements[0].products;
  assert.deepEqual(first, earlier);
  assert.equal(second['@id'], releaseProducts('2.0.1', ARTIFACTS)[0]);
  assert.deepEqual(rest.find((product) => product['@id'] === ociPurl(WASH, 'sha256:index')), { '@id': ociPurl(WASH, 'sha256:index') });
});

test('publishing refuses a release image the release does not promote', () => {
  const missing = /release product pkg:oci\/wash@2\.0\.1-all-features\?repository_url=ghcr\.io%2Fwasmcloud%2Fwash is not an image this release promotes/;
  const promoted = images('2.0.1').filter(({ tag }) => tag !== '2.0.1-all-features');
  assert.throws(() => publishedVex(document('2.0.1'), '2.0.1', ARTIFACTS, promoted, RELEASE), missing);
  assert.throws(() => publishedVex(document('2.0.1'), '2.0.1', ARTIFACTS, images('2.0.0'), RELEASE), /pkg:oci\/wash@2\.0\.1\?.* is not an image this release promotes/);
});

function repo(version, lockVersion, ignored = [ADVISORY]) {
  const root = mkdtempSync(join(tmpdir(), 'release-vex-test-'));
  for (const dir of ['.cargo', '.github/workflows', 'vex']) mkdirSync(join(root, dir), { recursive: true });
  writeFileSync(join(root, 'Cargo.toml'), `[workspace.package]\nversion = "${version}"\n`);
  writeFileSync(join(root, 'Cargo.lock'), `version = 4\n\n[[package]]\nname = "zstd"\nversion = "${lockVersion}"\n`);
  writeFileSync(join(root, '.cargo/audit.toml'), `[advisories]\nignore = ${JSON.stringify(ignored)}\n`);
  writeFileSync(join(root, 'osv-scanner.toml'), ignored.map((id) => `[[IgnoredVulns]]\nid = "${id}"\nreason = "VEX not_affected"\n`).join('\n'));
  writeFileSync(join(root, '.github/workflows/wash.yml'), `  artifact: ${BINARY}\n`);
  writeFileSync(join(root, 'vex/wasmcloud.openvex.json'), `${JSON.stringify(document(), null, 2)}\n`);
  return root;
}

function run(root, script, ...args) {
  return spawnSync(process.execPath, [fileURLToPath(new URL(script, import.meta.url)), ...args], { cwd: root, encoding: 'utf8' });
}

test('CLI moves the VEX file after the version bump and writes the summary', () => {
  const root = repo('2.0.1', '0.13.3');
  try {
    const summary = join(root, 'summary.md');
    let result = run(root, './release-vex.mjs', '--from', '2.0.0', '--to', '2.0.1', '--summary', summary);
    assert.equal(result.status, 0, result.stderr);
    assert.match(readFileSync(summary, 'utf8'), /RUSTSEC-2026-0001/);
    result = run(root, './check-vex.mjs', '--release');
    assert.equal(result.status, 0, result.stderr);
    assert.doesNotMatch(result.stdout, /::warning/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('CLI refuses to run before the version bump', () => {
  const root = repo('2.0.0', '0.13.3');
  try {
    const result = run(root, './release-vex.mjs', '--from', '2.0.0', '--to', '2.0.1');
    assert.equal(result.status, 1);
    assert.match(result.stderr, /bump it to 2\.0\.1 first/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('check-vex warns about a moved dependency between releases and fails a release', () => {
  const root = repo('2.0.0', '0.13.4');
  try {
    let result = run(root, './check-vex.mjs');
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /::warning title=VEX assessment out of date::RUSTSEC-2026-0001 was assessed against pkg:cargo\/zstd@0\.13\.3, but Cargo\.lock has 0\.13\.4/);
    result = run(root, './check-vex.mjs', '--release');
    assert.equal(result.status, 1);
    assert.match(result.stderr, /reassess before releasing 2\.0\.0/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('CLI retires an advisory after the dependency update removes its ignore', () => {
  const root = repo('2.0.0', '0.13.4', []);
  try {
    let result = run(root, './check-vex.mjs');
    assert.equal(result.status, 0, result.stderr);
    assert.doesNotMatch(result.stdout, /::warning/);
    writeFileSync(join(root, 'Cargo.toml'), '[workspace.package]\nversion = "2.0.1"\n');
    result = run(root, './release-vex.mjs', '--from', '2.0.0', '--to', '2.0.1');
    assert.equal(result.status, 0, result.stderr);
    result = run(root, './check-vex.mjs', '--release');
    assert.equal(result.status, 0, result.stderr);
    const doc = JSON.parse(readFileSync(join(root, 'vex/wasmcloud.openvex.json'), 'utf8'));
    assert.equal(doc.statements[0].status, 'fixed');
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

function publish(root, out, env) {
  return spawnSync(process.execPath, [fileURLToPath(new URL('./release-vex.mjs', import.meta.url)), '--publish', out], {
    cwd: root,
    encoding: 'utf8',
    env: { ...process.env, ...env },
  });
}

test('CLI publishes the release copy by digest and leaves the VEX file alone', () => {
  const root = repo('2.0.0', '0.13.3');
  try {
    execFileSync('git', ['init', '--quiet'], { cwd: root });
    execFileSync('git', ['-c', 'user.name=Test', '-c', 'user.email=test@example.com', '-c', 'commit.gpgsign=false',
      'commit', '--quiet', '--allow-empty', '-m', 'release'], {
      cwd: root,
      env: { ...process.env, GIT_AUTHOR_DATE: NOW, GIT_COMMITTER_DATE: NOW },
    });
    const releaseEnv = { GITHUB_REPOSITORY: 'wasmCloud/wasmCloud', MERGE_SHA: 'HEAD' };
    const source = readFileSync(join(root, 'vex/wasmcloud.openvex.json'), 'utf8');
    const out = join(root, 'published.json');
    const plan = JSON.stringify([
      { key: 'wash', image: WASH, tag: '2.0.0', digest: 'sha256:index', name: 'wash' },
      { key: 'wash_all_features', image: WASH, tag: '2.0.0-all-features', digest: 'sha256:all-index', name: 'wash-all-features' },
    ]);
    const platforms = {
      wash: { arm64: 'sha256:arm64', amd64: 'sha256:amd64' },
      'wash-all-features': { amd64: 'sha256:all-amd64', arm64: 'sha256:all-arm64' },
    };

    let result = publish(root, out, { ...releaseEnv, PLAN: plan, PLATFORMS: JSON.stringify(platforms) });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(readFileSync(join(root, 'vex/wasmcloud.openvex.json'), 'utf8'), source);
    const published = JSON.parse(readFileSync(out, 'utf8'));
    assert.equal(published['@id'], 'https://github.com/wasmCloud/wasmCloud/releases/download/v2.0.0/wasmcloud.openvex.json');
    assert.equal(published.version, 1);
    assert.equal(published.timestamp, NOW);
    assert.equal(published.last_updated, NOW);
    assert.equal(published.statements[0].timestamp, JSON.parse(source).timestamp);
    checkVex(published, [ADVISORY], '2.0.0', ARTIFACTS);
    const ids = published.statements[0].products.map((product) => product['@id']);
    const tag = ids.indexOf(ociPurl(WASH, '2.0.0'));
    assert.deepEqual(ids.slice(tag + 1, tag + 4), ['sha256:index', 'sha256:amd64', 'sha256:arm64'].map((digest) => ociPurl(WASH, digest)));
    assert.ok(ids.includes(ociPurl(WASH, 'sha256:all-arm64')));

    const first = readFileSync(out, 'utf8');
    result = publish(root, out, { ...releaseEnv, PLAN: plan, PLATFORMS: JSON.stringify(platforms) });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(readFileSync(out, 'utf8'), first);

    result = publish(root, out, { ...releaseEnv, MERGE_SHA: '', PLAN: plan, PLATFORMS: JSON.stringify(platforms) });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /GITHUB_REPOSITORY and MERGE_SHA are required to publish/);

    delete platforms['wash-all-features'];
    result = publish(root, out, { ...releaseEnv, PLAN: plan, PLATFORMS: JSON.stringify(platforms) });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /wash-all-features: no platform digests were scanned/);

    result = publish(root, out, { PLAN: plan, PLATFORMS: '' });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /PLAN and PLATFORMS are required to publish/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
