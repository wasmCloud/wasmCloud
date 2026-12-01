import assert from 'node:assert/strict';
import { it } from 'node:test';

import { helmTemplate, yamlToDocs } from './lib/helm.mjs';

function render(tls, runtime = {}) {
  const group = { name: 'ingress', http: { enabled: true, port: 9191, tls } };
  const values = {
    global: { tls: { enabled: true }, certificates: { generate: false } },
    runtime: { ...runtime, hostGroups: [group] },
  };
  const docs = yamlToDocs(helmTemplate('charts/runtime-operator', 'test', [], { values }));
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
    // Long unit names, spaces and commas, as the host's parser accepts.
    [{ reloadInterval: '5 minutes' }, ['5 minutes']],
    [{ reloadInterval: '30 sec' }, ['30 sec']],
    [{ reloadInterval: '1 hour, 30 minutes' }, ['1 hour, 30 minutes']],
    [{ reloadInterval: '1wk 1day 1hr 1min 1sec' }, ['1wk 1day 1hr 1min 1sec']],
    [{ reloadInterval: '1,5h' }, ['1,5h']],
    [{ reloadInterval: '+1s' }, ['+1s']],
    [{ reloadInterval: '1000000 µsecs' }, ['1000000 µsecs']],
    [{ reloadInterval: '1d 02:03:04' }, ['1d 02:03:04']],
    [{ reloadInterval: '00:00:01' }, ['00:00:01']],
    [{ reloadInterval: '1043497w' }, ['1043497w']],
    [{ reloadInterval: '7304484d' }, ['7304484d']],
    [{ reloadInterval: '18446744073709551615ns' }, ['18446744073709551615ns']],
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
    '1.5ns', '1s1.5ns', '1s1,5 nanoseconds', '1s0.0nsec',
    '0.0000000001s', '1s100μs', ' ',
    // The host's parser rejects these too.
    '1μs', '1h,30m', '1 .5s', '1s ago', '1H', '1h,', '1mo', '1y', '+', '00:00:00.5',
    // Above the host's limits for weeks and days.
    '1043498w', '7304485d', '2000000w',
    // Numbers that overflow the host's 64-bit parse, or a total past its range.
    '99999999999999999999h', '18446744073709551616ns', '1d 9223372036854775808ns',
    '00018446744073709551615ns', '5124095576030431h',
  ]) {
    assert.throws(() => render({ enabled: true, reloadInterval }), /http\.tls\.reloadInterval must/, String(reloadInterval));
  }
});

it('restricts ingress TLS Secret permissions and keeps the directory mounted for rotation', () => {
  for (const certificate of [undefined, { secretName: 'external-tls' }]) {
    const { volumes, containers } = render({ enabled: true, certificate });
    const volume = volumes.find(({ name }) => name === 'tls-cert');
    // Written in decimal, so a YAML 1.2 parser reads the same mode.
    assert.equal(volume.secret.defaultMode, 0o400);
    assert.equal(volume.secret.secretName, certificate?.secretName ?? 'hostgroup-ingress-http-tls');
    const mount = containers[0].volumeMounts.find(({ name }) => name === volume.name);
    assert.equal(mount.readOnly, true);
    assert.equal(mount.subPath, undefined);
  }
});

it('requires fsGroup to read the owner-only TLS key as a non-root host', () => {
  assert.throws(
    () => render({ enabled: true }, { podSecurityContext: { fsGroup: null } }),
    /runtime\.podSecurityContext\.fsGroup/,
  );
  for (const runtime of [
    { podSecurityContext: { fsGroup: null, runAsUser: 0, runAsNonRoot: false } },
    { podSecurityContext: { fsGroup: null }, securityContext: { runAsUser: 0, runAsNonRoot: false } },
    { podSecurityContext: null, securityContext: { runAsUser: 0, runAsNonRoot: false } },
  ]) {
    render({ enabled: true }, runtime);
  }
  render({ enabled: false }, { podSecurityContext: { fsGroup: null } });
  assert.throws(
    () => render({ enabled: true }, { podSecurityContext: null }),
    /runtime\.podSecurityContext\.fsGroup/,
  );
});
