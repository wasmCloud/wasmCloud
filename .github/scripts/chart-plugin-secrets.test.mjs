// Renders the runtime-operator chart with a host group's `pluginSecrets`,
// `trustBundles` and `identities`, and checks both what it produces and what
// it refuses.
//
// The host parses these blocks strictly, so a typo the chart rendered would
// stop every host in the group from starting. values.schema.json refuses each
// such value before anything renders, and names where it is.
//
// Invoked by .github/workflows/charts.yml. Needs `helm` and `yq` on PATH.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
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

// Refused by the schema at `path` under the host group, with an error
// matching `why`. Helm 4 writes the path as `/a/b/0`, Helm 3 as `a.b.0`.
function assertRefused(group, path, why) {
  const r = render(group);
  assert.ok(r.error, 'the chart rendered values it must refuse');
  const at = ['runtime', 'hostGroups', '0', ...path.split('.')]
    .map((p) => p.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
    .join('[./]');
  assert.match(r.stderr, new RegExp(at));
  assert.match(r.stderr, why);
}

// Helm 4 (santhosh-tekuri/jsonschema) and Helm 3 (gojsonschema) word the same
// failure differently; each pattern takes both.
const UNKNOWN = (key) => new RegExp(`additional propert(y|ies) '?${key}'? (is )?not allowed`, 'i');
const MISSING = (key) => new RegExp(`missing propert(y|ies) '?${key}'?|${key}:? is required`, 'i');
const EMPTY = /minLength|length must be greater than or equal to 1/i;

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
  // The host re-reads the config file as YAML, where an unquoted `true` or
  // `123` would be a bool or a number rather than the string it was given.
  it('keeps names and plugin ids that look like YAML scalars as strings', () => {
    const config = hostConfig({
      pluginSecrets: { true: { plugin: '123', keys: { token: 'apps/token' }, workloads: 'all' } },
    });
    assert.deepEqual(Object.keys(config.secrets), ['true']);
    assert.equal(config.secrets.true.plugin, '123');
  });

  it('accepts each refresh duration form the host reads', () => {
    for (const refresh of ['30s', '1m30s', '1.5h', '500ms', '1 hour, 30 minutes', '1d 01:30:00', '01:30:00', '1w 2d']) {
      const config = hostConfig({
        identities: { i: { secretName: 'c', certKey: 'tls.crt', keyKey: 'tls.key', refresh } },
      });
      assert.equal(config.identities.i.refresh, refresh);
    }
  });
});

describe('host plugin secrets the schema refuses', () => {
  const cases = [
    ['a misspelled selector field', secret([{ namespace: 'billing', knd: 'WorkloadDeployment', name: 'r' }]),
      'pluginSecrets.s.workloads.0', UNKNOWN('knd')],
    ['a selector without a namespace', secret([{ name: 'api' }]),
      'pluginSecrets.s.workloads.0', MISSING('namespace')],
    ['an empty selector field', secret([{ namespace: 'billing', name: '' }]),
      'pluginSecrets.s.workloads.0.name', EMPTY],
    ['a kind without a name', secret([{ namespace: 'billing', kind: 'WorkloadDeployment' }]),
      'pluginSecrets.s.workloads.0', MISSING('name')],
    ['a uid without a kind', secret([{ namespace: 'billing', name: 'api', uid: '1234' }]),
      'pluginSecrets.s.workloads.0', MISSING('kind')],
    ['a selector that is not a map', secret(['billing']),
      'pluginSecrets.s.workloads.0', /want object|expected: object/i],
    ['workloads other than all', secret('All'), 'pluginSecrets.s.workloads', /oneOf/i],
    ['an empty workloads list', secret([]), 'pluginSecrets.s.workloads', /oneOf/i],
    ['missing workloads', secret(undefined), 'pluginSecrets.s', MISSING('workloads')],
    ['an entry key the chart would drop', secret('all', { namespace: 'billing' }),
      'pluginSecrets.s', UNKNOWN('namespace')],
    ['an empty plugin', secret('all', { plugin: '' }), 'pluginSecrets.s.plugin', EMPTY],
    ['empty keys', secret('all', { keys: {} }), 'pluginSecrets.s.keys', /minProperties|at least 1 propert/i],
    ['a key mapped to nothing', secret('all', { keys: { token: '' } }), 'pluginSecrets.s.keys.token', EMPTY],
    ['an unknown trust bundle field', { trustBundles: { t: { secretName: 'ca', caKey: 'ca.crt', root: 'replace' } } },
      'trustBundles.t', UNKNOWN('root')],
    ['a trust bundle roots value', { trustBundles: { t: { ca: '/ca.pem', roots: 'Replace' } } },
      'trustBundles.t.roots', /one of/i],
    ['a trust bundle without a CA', { trustBundles: { t: { roots: 'add' } } }, 'trustBundles.t', /anyOf/i],
    ['a CA key without a Secret', { trustBundles: { t: { caKey: 'ca.crt' } } }, 'trustBundles.t', /anyOf/i],
    ['identity keys without a Secret', { identities: { i: { certKey: 'tls.crt', keyKey: 'tls.key' } } },
      'identities.i', /anyOf/i],
    ['an unknown identity field',
      { identities: { i: { secretName: 'c', certKey: 'tls.crt', keyKey: 'tls.key', refesh: '1m' } } },
      'identities.i', UNKNOWN('refesh')],
    ['an identity without a key', { identities: { i: { cert: '/c.pem' } } }, 'identities.i', /anyOf/i],
    ...['five minutes', '5', '0', '0s', '0m 0s', '1h 30h', '30s 1m', '1y', '1.5ns', '-5s'].map((refresh) => [
      `a refresh of ${JSON.stringify(refresh)}`,
      { identities: { i: { cert: '/c.pem', key: '/k.pem', refresh } } },
      'identities.i.refresh',
      /pattern|does not match|'not' failed|must not validate/i,
    ]),
  ];
  for (const [what, group, path, why] of cases) {
    it(`refuses ${what}`, () => assertRefused(group, path, why));
  }

  // A template `fail` reaches `helm lint` only as an INFO line; a schema
  // violation fails it.
  it('fails helm lint on a refused selector', () => {
    const values = { runtime: { hostGroups: [{ name: 'default', plugins: [NATS], ...secret([{ name: 'api' }]) }] } };
    const r = spawnSync('helm', ['lint', CHART_DIR, '-f', '-'], { input: JSON.stringify(values), encoding: 'utf8' });
    assert.notEqual(r.status, 0, r.stdout);
  });
});
