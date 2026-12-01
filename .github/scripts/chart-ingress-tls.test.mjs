import assert from 'node:assert/strict';
import { it } from 'node:test';

import { helmTemplate, yamlToDocs } from './lib/helm.mjs';

function render(tls) {
  const group = { name: 'ingress', http: { enabled: true, port: 9191, tls } };
  const values = {
    global: { tls: { enabled: true }, certificates: { generate: false } },
    runtime: { hostGroups: [group] },
  };
  const docs = yamlToDocs(helmTemplate('charts/runtime-operator', 'test', [], { values }));
  const deployment = docs.find((doc) => doc.kind === 'Deployment' && doc.metadata.name === 'hostgroup-ingress');
  return deployment.spec.template.spec.containers[0];
}

it('defaults TLS reload for custom host groups and honors explicit overrides', () => {
  for (const [options, expected] of [
    [{}, ['30s']],
    [{ reloadInterval: '' }, []],
    [{ reloadInterval: '1m30s' }, ['1m30s']],
  ]) {
    const { args, env } = render({ enabled: true, ...options });
    assert.ok(!args.some((arg) => arg.startsWith('--tls-reload-interval')));
    assert.deepEqual(env.filter(({ name }) => name === 'WASH_TLS_RELOAD_INTERVAL').map(({ value }) => value), expected);
  }
});

it('omits the reload interval when the HTTP listener uses plaintext', () => {
  const { env } = render({ enabled: false });
  assert.ok(!env.some(({ name }) => name === 'WASH_TLS_RELOAD_INTERVAL'));
});

it('refuses zero TLS reload intervals at render time', () => {
  for (const reloadInterval of [0, '0s', '0h0m']) {
    assert.throws(() => render({ enabled: true, reloadInterval }), /http\.tls\.reloadInterval must/);
  }
});
