// Checks the runtime-operator chart's values.schema.json, which closes each
// `runtime.hostGroups[]` entry over the keys the chart reads. A misspelled
// block such as `pluginSecret:` is refused rather than dropped.
//
// Invoked by .github/workflows/charts.yml. Needs `helm` and `yq` on PATH.

import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { describe, it } from 'node:test';

import { helmTemplate } from './lib/helm.mjs';

const CHART_DIR = 'charts/runtime-operator';

// Values files in this repository that install the chart.
const REPO_VALUES = [
  'charts/runtime-operator/values.local.yaml',
  'deploy/external-nats/values.external-nats-auth.yaml',
  'deploy/external-nats/values.external-nats-ngs.yaml',
  'deploy/external-nats/values.external-nats-tls.yaml',
  'examples/local-ingress/deploy/values.local-ingress.yaml',
  'scripts/k6bench/values.yaml',
];

// Helm 3.17 and older word this `Additional property X is not allowed`.
const UNKNOWN = (key) => new RegExp(`additional propert(y|ies) '?${key}'? (is )?not allowed`, 'i');

function render(group) {
  const values = { runtime: { hostGroups: [{ name: 'default', ...group }] } };
  try {
    return { stdout: helmTemplate(CHART_DIR, 'x', [], { values }) };
  } catch (err) {
    return { error: err, stderr: String(err.stderr ?? err.message) };
  }
}

describe('runtime-operator values schema', () => {
  it('accepts the default values', () => {
    execFileSync('helm', ['template', 'x', CHART_DIR], { stdio: 'pipe' });
  });

  for (const file of REPO_VALUES) {
    it(`accepts ${file}`, () => {
      execFileSync('helm', ['template', 'x', CHART_DIR, '-f', file], { stdio: 'pipe' });
    });
  }

  for (const typo of ['pluginSecret', 'trustBundle', 'identity', 'hostPlugin', 'nodeselector']) {
    it(`refuses a host group's misspelled \`${typo}\``, () => {
      const r = render({ [typo]: {} });
      assert.ok(r.error, `rendered with ${typo}`);
      assert.match(r.stderr, UNKNOWN(typo));
    });
  }

  // A template `fail` reaches `helm lint` only as an INFO line; a schema
  // violation fails it.
  it('fails helm lint on a misspelled block', () => {
    const r = spawnSync('helm', ['lint', CHART_DIR, '-f', '-'], {
      input: JSON.stringify({ runtime: { hostGroups: [{ name: 'default', pluginSecret: {} }] } }),
      encoding: 'utf8',
    });
    assert.notEqual(r.status, 0, r.stdout);
    assert.match(r.stdout + r.stderr, UNKNOWN('pluginSecret'));
  });

  it('leaves the removed `wasmcloudNats` to its migration message', () => {
    const r = render({ wasmcloudNats: { config: { url: 'nats://nats:4222' } } });
    assert.ok(r.error, 'rendered with wasmcloudNats');
    assert.match(r.stderr, /runtime\.hostGroups\[\]\.wasmcloudNats has been removed/);
  });
});
