// Renders the runtime-operator chart with a host group's `pluginSecrets`,
// `trustBundles` and `identities`, and checks both what it produces and what
// it refuses.
//
// The host parses these blocks strictly, so a typo the chart rendered would
// stop every host in the group from starting. The chart refuses each such
// value at render time instead, naming the entry.
//
// Invoked by .github/workflows/charts.yml. Needs `helm` and `yq` on PATH.

import assert from 'node:assert/strict';
import { describe, it } from 'node:test';

import { helmTemplate, yamlToDocs } from './lib/helm.mjs';

const CHART_DIR = 'charts/runtime-operator';

// A plugin entry that makes the group render a host config file.
const NATS = { id: 'wasmcloud-nats', config: { url: 'nats://nats:4222' } };

function render(group) {
  const values = { runtime: { hostGroups: [{ name: 'default', plugins: [NATS], ...group }] } };
  try {
    return { stdout: helmTemplate(CHART_DIR, 'x', [], { values }) };
  } catch (err) {
    return { error: err, stderr: String(err.stderr ?? err.message) };
  }
}

function hostConfig(group) {
  const r = render(group);
  assert.ifError(r.error);
  const configMap = yamlToDocs(r.stdout).find(
    (d) => d.kind === 'ConfigMap' && d.metadata.name === 'hostgroup-default-host-config',
  );
  assert.ok(configMap, 'no host config ConfigMap rendered');
  return yamlToDocs(configMap.data['config.yaml'])[0];
}

function assertRefused(group, pattern) {
  const r = render(group);
  assert.ok(r.error, 'the chart rendered values it must refuse');
  assert.match(r.stderr, pattern);
}

// A pluginSecrets entry named `s` with `workloads` replaced.
function secret(workloads, extra = {}) {
  return { pluginSecrets: { s: { plugin: 'vault', keys: { token: 'apps/token' }, workloads, ...extra } } };
}

describe('host plugin secrets render', () => {
  it('passes each workloads selector form through unchanged', () => {
    const workloads = [
      { namespace: 'billing' },
      { namespace: 'billing', name: 'api' },
      { namespace: 'billing', kind: 'WorkloadDeployment', name: 'reports' },
      { namespace: 'billing', kind: 'WorkloadDeployment', name: 'reports', uid: '1234' },
    ];
    assert.deepEqual(hostConfig(secret(workloads)).secrets.s, {
      plugin: 'vault',
      keys: { token: 'apps/token' },
      workloads,
    });
  });

  // The host reads a YAML null as an absent field.
  it('accepts null optional fields', () => {
    const config = hostConfig({
      ...secret([{ namespace: 'billing', name: 'api', kind: null, uid: null }]),
      trustBundles: { t: { ca: '/etc/ssl/ca.pem', roots: null } },
    });
    assert.equal(config.secrets.s.workloads[0].name, 'api');
    assert.equal(config.trustBundles.t.ca, '/etc/ssl/ca.pem');
  });

  it('passes workloads: all through', () => {
    assert.equal(hostConfig(secret('all')).secrets.s.workloads, 'all');
  });

  it('renders TLS entries from Secrets and image paths', () => {
    const config = hostConfig({
      trustBundles: {
        mounted: { secretName: 'ca', caKey: 'ca.crt', roots: 'replace' },
        baked: { ca: '/etc/ssl/ca.pem' },
      },
      identities: {
        mounted: { secretName: 'client', certKey: 'tls.crt', keyKey: 'tls.key' },
        baked: { cert: '/etc/tls/c.pem', key: '/etc/tls/k.pem', refresh: '5m' },
      },
    });
    assert.deepEqual(config.trustBundles, {
      mounted: { ca: '/etc/wasmcloud/host-plugin-tls/ca/ca.crt', roots: 'replace' },
      baked: { ca: '/etc/ssl/ca.pem' },
    });
    assert.deepEqual(config.identities, {
      mounted: {
        cert: '/etc/wasmcloud/host-plugin-tls/client/tls.crt',
        key: '/etc/wasmcloud/host-plugin-tls/client/tls.key',
        refresh: '30s',
      },
      baked: { cert: '/etc/tls/c.pem', key: '/etc/tls/k.pem', refresh: '5m' },
    });
  });
});

describe('host plugin secrets the chart refuses', () => {
  const cases = [
    ['a misspelled selector field', secret([{ namespace: 'billing', knd: 'WorkloadDeployment', name: 'r' }]),
      /pluginSecrets\.s: a `workloads` selector sets knd; it takes only/],
    ['a selector without a namespace', secret([{ name: 'api' }]),
      /pluginSecrets\.s: each `workloads` selector needs a `namespace`/],
    ['an empty selector field', secret([{ namespace: 'billing', name: '' }]),
      /pluginSecrets\.s: a `workloads` selector's `name` must be a nonempty string/],
    ['a kind without a name', secret([{ namespace: 'billing', kind: 'WorkloadDeployment' }]),
      /pluginSecrets\.s: a `workloads` selector with a `kind` needs the owner's `name` too/],
    ['a uid without a kind', secret([{ namespace: 'billing', name: 'api', uid: '1234' }]),
      /pluginSecrets\.s: a `workloads` selector with a `uid` needs the owner's `kind` and `name`/],
    ['a selector that is not a map', secret(['billing']),
      /pluginSecrets\.s: each `workloads` selector must be a map with a `namespace`/],
    ['workloads other than all', secret('All'), /pluginSecrets\.s needs `workloads`: `all`, or a list/],
    ['an empty workloads list', secret([]), /pluginSecrets\.s needs `workloads`: `all`, or a list/],
    ['missing workloads', secret(undefined), /pluginSecrets\.s needs `workloads`/],
    ['an entry key the chart would drop', secret('all', { namespace: 'billing' }),
      /pluginSecrets\.s sets namespace; an entry takes only `plugin`, `keys` and `workloads`/],
    ['missing plugin', secret('all', { plugin: '' }), /pluginSecrets\.s needs a `plugin`/],
    ['empty keys', secret('all', { keys: {} }), /pluginSecrets\.s needs `keys`/],
    ['a key mapped to nothing', secret('all', { keys: { token: '' } }),
      /pluginSecrets\.s: `keys\.token` must name the key the plugin is asked for/],
    ['an unknown trust bundle field', { trustBundles: { t: { secretName: 'ca', caKey: 'ca.crt', root: 'replace' } } },
      /trustBundles\.t sets root; an entry takes only/],
    ['a trust bundle roots value', { trustBundles: { t: { ca: '/ca.pem', roots: 'Replace' } } },
      /trustBundles\.t: `roots` must be `add` or `replace`, got Replace/],
    ['a trust bundle without a CA', { trustBundles: { t: { roots: 'add' } } },
      /trustBundles\.t needs `secretName` and `caKey`, or `ca`/],
    ['a CA key without a Secret', { trustBundles: { t: { caKey: 'ca.crt' } } },
      /trustBundles\.t: `caKey` requires `secretName`/],
    ['identity keys without a Secret', { identities: { i: { certKey: 'tls.crt', keyKey: 'tls.key' } } },
      /identities\.i: `certKey` and `keyKey` require `secretName`/],
    ['an unknown identity field',
      { identities: { i: { secretName: 'c', certKey: 'tls.crt', keyKey: 'tls.key', refesh: '1m' } } },
      /identities\.i sets refesh; an entry takes only/],
    ['an identity without a key', { identities: { i: { cert: '/c.pem' } } },
      /identities\.i needs `secretName`, `certKey` and `keyKey`, or `cert` and `key`/],
  ];
  for (const [what, group, pattern] of cases) {
    it(`refuses ${what}`, () => assertRefused(group, pattern));
  }
});
