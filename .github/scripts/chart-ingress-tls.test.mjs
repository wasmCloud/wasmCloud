import assert from 'node:assert/strict';
import { it } from 'node:test';

import { helmTemplate, yamlToDocs } from './lib/helm.mjs';

function render(tls) {
  const group = { name: 'ingress', http: { enabled: true, port: 9191, tls } };
  const values = {
    global: { tls: { enabled: true }, certificates: { generate: false } },
    runtime: { hostGroups: [group] },
  };
  const yaml = helmTemplate('charts/runtime-operator', 'test', [], { values });
  // Kubernetes uses YAML 1.1 octal modes; yq uses YAML 1.2. Normalize modes
  // to decimal so the assertions check the permissions Kubernetes applies.
  const docs = yamlToDocs(yaml.replace(/^(\s+defaultMode: )0([0-7]+)$/gm,
    (_, prefix, mode) => `${prefix}${Number.parseInt(mode, 8)}`));
  const deployment = docs.find((doc) => doc.kind === 'Deployment' && doc.metadata.name === 'hostgroup-ingress');
  return deployment.spec.template.spec;
}

it('defaults TLS reload for custom host groups and honors explicit overrides', () => {
  for (const [options, expected] of [
    [{}, ['30s']],
    [{ reloadInterval: '' }, []],
    [{ reloadInterval: '1s' }, ['1s']],
    [{ reloadInterval: '1000ms' }, ['1000ms']],
    [{ reloadInterval: '1000000us' }, ['1000000us']],
    [{ reloadInterval: '1s100µs' }, ['1s100µs']],
    [{ reloadInterval: '1000000000ns' }, ['1000000000ns']],
    [{ reloadInterval: '999ms999us1000ns' }, ['999ms999us1000ns']],
    [{ reloadInterval: '1s1.0000001ms' }, ['1s1.0000001ms']],
    [{ reloadInterval: '1s1.0001us' }, ['1s1.0001us']],
    [{ reloadInterval: '0.5m' }, ['0.5m']],
    [{ reloadInterval: '0s1000ms' }, ['0s1000ms']],
    [{ reloadInterval: '1.000000001s' }, ['1.000000001s']],
    [{ reloadInterval: '1m30s' }, ['1m30s']],
    [{ reloadInterval: '1d 12h' }, ['1d 12h']],
    [{ reloadInterval: '1w1d' }, ['1w1d']],
    [{ reloadInterval: ' 1s ' }, ['1s']],
  ]) {
    const { args, env } = render({ enabled: true, ...options }).containers[0];
    assert.ok(!args.some((arg) => arg.startsWith('--tls-reload-interval')));
    assert.deepEqual(env.filter(({ name }) => name === 'WASH_TLS_RELOAD_INTERVAL').map(({ value }) => value), expected);
  }
});

it('omits the reload interval when the HTTP listener uses plaintext', () => {
  const { env } = render({ enabled: false }).containers[0];
  assert.ok(!env.some(({ name }) => name === 'WASH_TLS_RELOAD_INTERVAL'));
});

it('refuses TLS reload intervals below one second and invalid durations at render time', () => {
  for (const reloadInterval of [
    0, '0s', '0h0m', '1ns', '999ms', '0.999999999s', '0.0001h',
    '999ms999us999ns', '999.999999999ms',
    '-1s', 'soon', '1', '1h1h', '1s1h', '0.5m30s', '0.5d',
    '1.5ns', '0.0000000001s', '1s100μs', ' ',
  ]) {
    assert.throws(() => render({ enabled: true, reloadInterval }), /http\.tls\.reloadInterval must/, String(reloadInterval));
  }
});

it('restricts ingress TLS Secret permissions and keeps the directory mounted for rotation', () => {
  for (const certificate of [undefined, { secretName: 'external-tls' }]) {
    const { volumes, containers } = render({ enabled: true, certificate });
    const volume = volumes.find(({ name }) => name === 'tls-cert');
    assert.equal(volume.secret.defaultMode, 0o400);
    assert.equal(volume.secret.secretName, certificate?.secretName ?? 'hostgroup-ingress-http-tls');
    const mount = containers[0].volumeMounts.find(({ name }) => name === volume.name);
    assert.equal(mount.readOnly, true);
    assert.equal(mount.subPath, undefined);
  }
});
