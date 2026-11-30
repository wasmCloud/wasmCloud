import assert from 'node:assert/strict';
import test from 'node:test';

import { restrictDispatch } from './bench-restrict-dispatch.mjs';

const policyPath = 'repos/wasmCloud/wasmCloud/actions/policies';
const policyName = 'Bench workflows: maintainers only';
const workflowPaths = ['bench', 'bench-run', 'bench-compare', 'k6bench', 'k6bench-run', 'gpubench', 'gpubench-run']
  .map((name) => `.github/workflows/${name}.yml`);

function fixture({ existing = true, installations = [{ id: 176225810, app_id: 801323, app_slug: 'octo-sts' }] } = {}) {
  const writes = [];
  const api = async (endpoint, options = {}) => {
    if (options.method) {
      writes.push({ endpoint, ...options });
      return { id: 6709 };
    }
    if (endpoint === 'orgs/wasmCloud/teams/ci-maintainers') return { id: 8660418 };
    if (endpoint === 'orgs/wasmCloud/teams/org-maintainers') return { id: 8660174 };
    if (endpoint === 'orgs/wasmCloud/installations') {
      assert.equal(options.paginate, true);
      return [{ installations: [{ id: 123, app_slug: 'another-app' }] }, { installations }];
    }
    if (endpoint === `${policyPath}?has_parents=false`) {
      assert.equal(options.paginate, true);
      return [{ policies: [{ id: 99, name: 'Other policy' }] },
        { policies: existing ? [{ id: 6709, name: policyName }] : [] }];
    }
    if (endpoint === `${policyPath}/6709`) return writes.at(-1).body;
    assert.fail(`unexpected API request: ${endpoint}`);
  };
  return { api, writes };
}

for (const existing of [true, false]) {
  test(`${existing ? 'updates' : 'creates'} the policy with the release app installation`, async () => {
    const { api, writes } = fixture({ existing });
    const stored = await restrictDispatch(api);
    assert.equal(writes.length, 1);
    assert.equal(writes[0].method, existing ? 'PUT' : 'POST');
    assert.equal(writes[0].endpoint, `${policyPath}${existing ? '/6709' : ''}`);
    assert.deepEqual(writes[0].body, stored);
    assert.equal(stored.name, policyName);
    assert.equal(stored.enforcement, 'active');
    assert.deepEqual(stored.conditions.workflow_path, { include: workflowPaths, exclude: [] });
    assert.deepEqual(stored.rules, [{
      type: 'restrict_actions_actors',
      parameters: { allowed_actors: [
        { id: 8660418, type: 'Team' },
        { id: 8660174, type: 'Team' },
        { id: 176225810, type: 'IntegrationInstallation' },
      ] },
    }]);
  });
}

test('refuses to change the policy for a missing, ambiguous, or invalid release installation', async () => {
  for (const ids of [[], [123, 456], [null], ['123'], [0]]) {
    const { api, writes } = fixture({ installations: ids.map((id) => ({ id, app_slug: 'octo-sts' })) });
    await assert.rejects(restrictDispatch(api), /could not resolve octo-sts installation/);
    assert.deepEqual(writes, []);
  }
});
