import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const script = fileURLToPath(new URL('../../scripts/bench/restrict-dispatch.sh', import.meta.url));
const workflowPaths = ['bench', 'bench-run', 'bench-compare', 'k6bench', 'k6bench-run', 'gpubench', 'gpubench-run']
  .map((name) => `.github/workflows/${name}.yml`);

function applyPolicy(t, { existing = true, installations = [
  { id: 123, app_id: 456, app_slug: 'another-app' },
  { id: 176225810, app_id: 801323, app_slug: 'octo-sts' },
] } = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'bench-policy-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, 'fixture.json'), JSON.stringify({ existing, installations }));
  writeFileSync(join(dir, 'gh'), `#!/usr/bin/env node
const { readFileSync, writeFileSync } = require('node:fs');
const { spawnSync } = require('node:child_process');
const { join } = require('node:path');
const dir = __dirname;
const fixture = JSON.parse(readFileSync(join(dir, 'fixture.json'), 'utf8'));
const args = process.argv.slice(2);
const endpoint = args.find((arg) => arg.startsWith('orgs/') || arg.startsWith('repos/')) || '';
const method = args.includes('-X') ? args[args.indexOf('-X') + 1] : 'GET';
let data;
if (method !== 'GET') {
  data = JSON.parse(readFileSync(args[args.indexOf('--input') + 1], 'utf8'));
  writeFileSync(join(dir, 'mutation.json'), JSON.stringify({ endpoint, method, data }));
  data.id = 6709;
} else if (endpoint.endsWith('/teams/ci-maintainers')) {
  data = { id: 8660418 };
} else if (endpoint.endsWith('/teams/org-maintainers')) {
  data = { id: 8660174 };
} else if (endpoint === 'orgs/wasmCloud/installations' && args.includes('--paginate')) {
  data = { installations: fixture.installations };
} else if (endpoint.endsWith('/policies?has_parents=false')) {
  data = { policies: fixture.existing ? [{ id: 6709, name: 'Bench workflows: maintainers only' }] : [] };
} else if (endpoint.endsWith('/policies/6709')) {
  data = JSON.parse(readFileSync(join(dir, 'mutation.json'), 'utf8')).data;
} else {
  console.error('Unexpected API request: ' + args.join(' '));
  process.exit(1);
}
const query = args.includes('--jq') ? args[args.indexOf('--jq') + 1] : '.';
const result = spawnSync('jq', ['-r', query], { input: JSON.stringify(data), encoding: 'utf8' });
process.stdout.write(result.stdout);
process.stderr.write(result.stderr);
process.exitCode = result.status;
`, { mode: 0o755 });
  const result = spawnSync('bash', [script], {
    env: { ...process.env, PATH: `${dir}${delimiter}${process.env.PATH}` },
    encoding: 'utf8',
  });
  return { result, mutation: () => JSON.parse(readFileSync(join(dir, 'mutation.json'), 'utf8')) };
}

for (const existing of [true, false]) {
  test(`${existing ? 'updates' : 'creates'} the policy with the release app installation`, (t) => {
    const { result, mutation } = applyPolicy(t, { existing });
    assert.equal(result.status, 0, result.stderr);
    const { endpoint, method, data } = mutation();
    assert.equal(method, existing ? 'PUT' : 'POST');
    assert.equal(endpoint, `repos/wasmCloud/wasmCloud/actions/policies${existing ? '/6709' : ''}`);
    assert.equal(data.enforcement, 'active');
    assert.deepEqual(data.conditions.workflow_path, { include: workflowPaths, exclude: [] });
    assert.deepEqual(data.rules, [{
      type: 'restrict_actions_actors',
      parameters: { allowed_actors: [
        { id: 8660418, type: 'Team' },
        { id: 8660174, type: 'Team' },
        { id: 176225810, type: 'IntegrationInstallation' },
      ] },
    }]);
  });
}

test('refuses to apply a policy without the release app installation', (t) => {
  const { result, mutation } = applyPolicy(t, { installations: [{ id: 123, app_slug: 'another-app' }] });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /could not resolve octo-sts installation/);
  assert.throws(mutation, { code: 'ENOENT' });
});
