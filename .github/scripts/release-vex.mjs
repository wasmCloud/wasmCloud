#!/usr/bin/env node
// Moves each VEX statement from release `--from` to release `--to`, after
// the release train bumps the workspace version. A statement that still
// suppresses a `.cargo/audit.toml` ignore is carried only while Cargo.lock
// still has every cargo subcomponent it names. A `not_affected` statement
// whose ignore was removed after a dependency update becomes `fixed` for
// `--to`, and is dropped from the release after that. The release PR's
// approval reviews what was carried.
//
// With `--publish FILE`, release-tag.yml writes the copy a release attaches,
// which also names each released image by its digests.

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { VEX_PATH, cargoPurl, describeDrift, lockDrift, ociPurl, readArtifacts, readCargo, readVex, releaseProducts } from './lib/vex.mjs';

// The cargo package names a statement's products name as subcomponents.
function cargoNames(statement) {
  const names = new Set();
  for (const product of statement.products ?? []) {
    for (const sub of product.subcomponents ?? []) {
      const pkg = cargoPurl(sub['@id']);
      if (pkg) names.add(pkg.name);
    }
  }
  return [...names].sort();
}

// The subcomponents a `fixed` statement records: each named package at the
// versions Cargo.lock now has. A package the lock dropped is left out.
function lockedSubcomponents(names, lock) {
  return names.flatMap((name) => [...(lock.get(name) ?? [])].sort().map((v) => ({ '@id': `pkg:cargo/${name}@${v}` })));
}

// Rewrites a statement for `to` as `fixed`, after its audit ignore was
// removed. Every assessed dependency version must be gone from Cargo.lock;
// otherwise the ignore was dropped without the update that fixes it.
function retire(statement, from, to, toIds, lock) {
  const name = statement.vulnerability?.name;
  const assessed = new Set();
  for (const product of statement.products) {
    for (const sub of product.subcomponents ?? []) assessed.add(sub['@id']);
  }
  const stale = [...assessed].filter((id) => {
    const pkg = cargoPurl(id);
    return pkg && lock.get(pkg.name)?.has(pkg.version);
  });
  assert.ok(!stale.length,
    `${name} is no longer ignored in .cargo/audit.toml, but Cargo.lock still has ${stale.join(', ')}; restore the ignore or update the dependency`);
  const subcomponents = lockedSubcomponents(cargoNames(statement), lock);
  const now = subcomponents.map((sub) => sub['@id'].replace(/^pkg:cargo\//, '')).join(', ') || 'none of the affected packages';
  statement.status = 'fixed';
  delete statement.justification;
  delete statement.impact_statement;
  delete statement.action_statement;
  statement.status_notes = `Fixed in v${to} by a dependency update; the v${to} Cargo.lock has ${now}. The v${from} release assets keep the earlier assessment.`;
  statement.products = toIds.map((id) => (subcomponents.length ? { '@id': id, subcomponents } : { '@id': id }));
}

// Returns a copy of `doc` covering `to`, the advisories it carried, and the
// names of the `fixed` ones it dropped because `from` already published them.
// `ignored` is the `.cargo/audit.toml` ignore list.
export function carryVex(doc, from, to, artifacts, lock, now, ignored) {
  const drift = lockDrift(doc, from, artifacts, lock, ignored).map(describeDrift);
  assert.ok(!drift.length, `reassess before releasing ${to}:\n${drift.join('\n')}`);
  const suppressing = new Set(ignored);
  const fromIds = releaseProducts(from, artifacts);
  const toIds = releaseProducts(to, artifacts);
  const next = structuredClone(doc);
  const carried = [];
  // A release candidate's fixes still have to reach the final release. OpenVEX
  // needs at least one statement, so keep the fixes if nothing else is left.
  const published = (statement) => statement.status === 'fixed'
    && !toIds.every((id) => statement.products.some((product) => product['@id'] === id));
  const drops = !from.includes('-') && !next.statements.every(published);
  const dropped = drops ? next.statements.filter(published).map((statement) => statement.vulnerability?.name) : [];
  if (drops) next.statements = next.statements.filter((statement) => !published(statement));
  for (const statement of next.statements) {
    const name = statement.vulnerability?.name;
    const byId = new Map(statement.products.map((product) => [product['@id'], product]));
    if (toIds.every((id) => byId.has(id))) continue;
    if (statement.status === 'not_affected' && !suppressing.has(name)) {
      retire(statement, from, to, toIds, lock);
      carried.push({ name, status: statement.status });
      continue;
    }
    if (statement.status === 'fixed') {
      // A fix stays fixed; record the dependency versions this release ships.
      // Keep status_notes as the history of the release that first fixed it.
      const subcomponents = lockedSubcomponents(cargoNames(statement), lock);
      statement.products = toIds.map((id) => (subcomponents.length ? { '@id': id, subcomponents } : { '@id': id }));
      carried.push({ name, status: statement.status });
      continue;
    }
    const added = toIds.map((id, i) => {
      const prior = byId.get(fromIds[i]);
      assert.ok(prior, `${name} lacks release product ${fromIds[i]}; assess it by hand`);
      return { ...structuredClone(prior), '@id': id };
    });
    // Each release's assets keep its own assessment, so `from` products go.
    statement.products = [
      ...statement.products.filter((product) => !fromIds.includes(product['@id']) && !toIds.includes(product['@id'])),
      ...added.map((product) => byId.get(product['@id']) ?? product),
    ];
    carried.push({ name, status: statement.status, justification: statement.justification });
  }
  if (carried.length || dropped.length) {
    next.version = doc.version + 1;
    next.last_updated = now;
  }
  return { doc: next, carried, dropped };
}

// Markdown for the release PR body, one line per carried advisory and one
// naming any that were dropped.
export function carriedSummary(carried, from, to, dropped = []) {
  const removed = dropped.length
    ? [`Dropped from the VEX file, already published as fixed: ${dropped.map((name) => `\`${name}\``).join(', ')}.`, '']
    : [];
  if (!carried.length) return removed.join('\n');
  const lines = carried.map(({ name, status, justification }) =>
    `- \`${name}\`: ${status}${justification ? ` (\`${justification}\`)` : ''}`);
  return [
    `**VEX:** these assessments were carried from v${from} to v${to}. Each \`not_affected\` dependency is unchanged in \`Cargo.lock\`; approving this PR confirms the code paths in each statement still hold. Each \`fixed\` statement records an advisory a dependency update resolved.`,
    '',
    ...lines,
    '',
    ...removed,
  ].join('\n');
}

// Returns the copy of `doc` that release `version` publishes. Scanners such
// as Trivy identify a scanned image by its manifest digest, not its tag, so a
// product for an image tag matches no scan. Each one is followed by a product
// per digest of that image, with the same subcomponents. `images` lists
// `{ image, tag, digests }` for every image the release promotes.
export function publishedVex(doc, version, artifacts, images, { repo, created }) {
  const aliases = new Map(images.map(({ image, tag, digests }) =>
    [ociPurl(image, tag), digests.map((digest) => ociPurl(image, digest))]));
  for (const id of releaseProducts(version, artifacts)) {
    assert.ok(!id.startsWith('pkg:oci/') || aliases.has(id), `release product ${id} is not an image this release promotes`);
  }

  // The release asset is a separate document, with reproducible issuance metadata.
  const next = structuredClone(doc);
  next['@id'] = `https://github.com/${repo}/releases/download/v${version}/wasmcloud.openvex.json`;
  next.version = 1;
  next.timestamp = created;
  next.last_updated = created;

  for (const statement of next.statements) {
    // Keep the assessment time when replacing its inherited document timestamp.
    statement.timestamp ??= doc.timestamp;
    const ids = new Set(statement.products.map((product) => product['@id']));
    statement.products = statement.products.flatMap((product) => {
      const added = (aliases.get(product['@id']) ?? []).filter((id) => !ids.has(id));
      for (const id of added) ids.add(id);
      return [product, ...added.map((id) => ({ ...structuredClone(product), '@id': id }))];
    });
  }
  return next;
}

// Writes the published copy to `out`. PLAN is the release-tag `images` step
// output, with each image's index digest; PLATFORMS is the `sboms` step
// output, with the platform manifest digests release-sboms.mjs scanned.
// GITHUB_REPOSITORY and MERGE_SHA identify the release asset and commit time.
function publish(out) {
  assert.ok(process.env.PLAN && process.env.PLATFORMS, 'PLAN and PLATFORMS are required to publish');
  const repo = process.env.GITHUB_REPOSITORY;
  const mergeSha = process.env.MERGE_SHA;
  assert.ok(repo && mergeSha, 'GITHUB_REPOSITORY and MERGE_SHA are required to publish');
  const platforms = JSON.parse(process.env.PLATFORMS);
  const images = JSON.parse(process.env.PLAN).map(({ image, tag, digest, name }) => {
    const scanned = platforms[name];
    assert.ok(scanned, `${name}: no platform digests were scanned`);
    const byArch = Object.keys(scanned).sort().map((arch) => scanned[arch]);
    return { image, tag, digests: [digest, ...byArch] };
  });
  const { version } = readCargo('.');
  const epoch = execFileSync('git', ['show', '-s', '--format=%ct', mergeSha], { encoding: 'utf8' }).trim();
  const created = new Date(Number(epoch) * 1000).toISOString().replace(/\.\d{3}Z$/, 'Z');
  const doc = publishedVex(readVex('.'), version, readArtifacts('.'), images, { repo, created });
  writeFileSync(out, `${JSON.stringify(doc, null, 2)}\n`);
  console.log(`published the ${version} VEX, naming each release image by its digests`);
}

function main(argv) {
  const usage = 'usage: release-vex.mjs --from X.Y.Z --to X.Y.Z [--summary FILE], or release-vex.mjs --publish FILE';
  const { values } = parseArgs({
    args: argv,
    options: {
      from: { type: 'string' },
      to: { type: 'string' },
      summary: { type: 'string' },
      publish: { type: 'string' },
    },
  });
  if (values.publish !== undefined) {
    assert.ok(values.publish && !values.from && !values.to && !values.summary, usage);
    publish(values.publish);
    return;
  }
  assert.ok(values.from && values.to, usage);
  const { ignored, version, lock } = readCargo('.');
  assert.equal(version, values.to, `Cargo.toml is at ${version}; bump it to ${values.to} first`);
  const now = new Date().toISOString().replace(/\.\d{3}Z$/, 'Z');
  const { doc, carried, dropped } = carryVex(readVex('.'), values.from, values.to, readArtifacts('.'), lock, now, ignored);
  writeFileSync(join('.', VEX_PATH), `${JSON.stringify(doc, null, 2)}\n`);
  if (values.summary) writeFileSync(values.summary, carriedSummary(carried, values.from, values.to, dropped));
  console.log(`carried ${carried.length} VEX statements from ${values.from} to ${values.to}, dropped ${dropped.length} already fixed`);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
