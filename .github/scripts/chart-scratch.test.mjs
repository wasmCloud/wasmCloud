import assert from 'node:assert/strict';
import { it } from 'node:test';

import { helmTemplate, yamlToDocs } from './lib/helm.mjs';

function render(runtime = {}) {
  const docs = yamlToDocs(helmTemplate('charts/runtime-operator', 'test', [], {
    values: { runtime },
  }));
  const deployment = docs.find((doc) => doc.kind === 'Deployment' && doc.metadata.name === 'hostgroup-default');
  assert.ok(deployment, 'no default host deployment rendered');
  const pod = deployment.spec.template.spec;
  return { pod, host: pod.containers.find(({ name }) => name === 'host') };
}

it('backs the default user cache with writable emptyDir under the restricted security context', () => {
  const { pod, host } = render();
  assert.equal(pod.securityContext.runAsNonRoot, true);
  assert.equal(pod.securityContext.runAsUser, 65532);
  assert.equal(pod.securityContext.fsGroup, 65532);
  assert.equal(host.securityContext.readOnlyRootFilesystem, true);
  assert.equal(host.securityContext.allowPrivilegeEscalation, false);
  assert.deepEqual(host.securityContext.capabilities.drop, ['ALL']);
  assert.deepEqual(host.env.filter(({ name }) => name === 'HOME'), [{ name: 'HOME', value: '/tmp' }]);
  const mount = host.volumeMounts.find(({ mountPath }) => mountPath === '/tmp');
  assert.ok(mount);
  assert.notEqual(mount.readOnly, true);
  assert.deepEqual(pod.volumes.find(({ name }) => name === mount.name).emptyDir, {});
  assert.ok(!host.args.some((arg) => arg.startsWith('--scratch-root=')));
});

it('preserves private scratch permissions when persistent volumes are mounted again', () => {
  assert.equal(render().pod.securityContext.fsGroupChangePolicy, 'OnRootMismatch');
  assert.equal(render({ podSecurityContext: { fsGroupChangePolicy: 'Always' } }).pod.securityContext.fsGroupChangePolicy, 'Always');
});

it('renders a custom scratch directory inside a mounted volume', () => {
  const { pod, host } = render({
    hostGroups: [{
      name: 'default',
      scratchRoot: '/scratch/workloads',
      volumes: [{ name: 'workload-scratch', emptyDir: {} }],
      volumeMounts: [{ name: 'workload-scratch', mountPath: '/scratch' }],
    }],
  });
  assert.ok(host.args.includes('--scratch-root=/scratch/workloads'));
  assert.ok(host.volumeMounts.some(({ name, mountPath }) => name === 'workload-scratch' && mountPath === '/scratch'));
  assert.deepEqual(pod.volumes.find(({ name }) => name === 'workload-scratch').emptyDir, {});
});

for (const [scratchRoot, mountPath] of [
  ['/scratch', '/scratch'],
  ['/scratch/', '/scratch'],
  ['/scratch/child/..', '/scratch'],
  ['/scratch', '/scratch/./'],
]) {
  it(`refuses scratchRoot ${scratchRoot} at volume mount root ${mountPath}`, () => {
    assert.throws(() => render({
      hostGroups: [{
        name: 'default',
        scratchRoot,
        volumes: [{ name: 'workload-scratch', emptyDir: {} }],
        volumeMounts: [{ name: 'workload-scratch', mountPath }],
      }],
    }), /hostGroup default: `scratchRoot` .* equals volumeMounts mountPath .*choose a private child directory/);
  });
}

for (const scratchRoot of ['/tmp', '/tmp/.', '/oci-cache', '/oci-cache/']) {
  it(`refuses scratchRoot ${scratchRoot} at a built-in writable volume mount root`, () => {
    assert.throws(() => render({
      hostGroups: [{ name: 'default', scratchRoot }],
    }), /hostGroup default: `scratchRoot` .* equals volumeMounts mountPath .*choose a private child directory/);
  });
}
