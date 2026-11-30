#!/usr/bin/env node
// Apply the bench actor policy with repository Administration: write and
// organization Administration: read to resolve the app installation.

import { execFileSync } from 'node:child_process';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const policyPath = 'repos/wasmCloud/wasmCloud/actions/policies';
const policyName = 'Bench workflows: maintainers only';

function ghApi(endpoint, { method = 'GET', body, paginate = false } = {}) {
  const args = ['api', endpoint, '--method', method, '-H', 'X-GitHub-Api-Version: 2026-03-10'];
  if (paginate) args.push('--paginate', '--slurp');
  if (body !== undefined) args.push('--input', '-');
  return JSON.parse(execFileSync('gh', args, {
    encoding: 'utf8',
    input: body === undefined ? undefined : JSON.stringify(body),
    stdio: ['pipe', 'pipe', 'inherit'],
  }));
}

function needId(id, label) {
  if (!Number.isSafeInteger(id) || id <= 0) throw new Error(`could not resolve ${label}`);
  return id;
}

async function listEntries(api, endpoint, field) {
  const pages = await api(endpoint, { paginate: true });
  if (!Array.isArray(pages) || pages.some((page) => !Array.isArray(page?.[field]))) {
    throw new Error(`invalid ${field} response from ${endpoint}`);
  }
  return pages.flatMap((page) => page[field]);
}

export async function restrictDispatch(api = ghApi) {
  const ci = needId((await api('orgs/wasmCloud/teams/ci-maintainers'))?.id, 'ci-maintainers');
  const org = needId((await api('orgs/wasmCloud/teams/org-maintainers'))?.id, 'org-maintainers');
  const installations = (await listEntries(api, 'orgs/wasmCloud/installations', 'installations'))
    .filter((installation) => installation?.app_slug === 'octo-sts');
  // Actions actor policies identify installed GitHub Apps by installation ID.
  const release = needId(installations.length === 1 ? installations[0].id : undefined, 'octo-sts installation');

  const policies = (await listEntries(api, `${policyPath}?has_parents=false`, 'policies'))
    .filter((policy) => policy?.name === policyName);
  if (policies.length > 1) throw new Error(`multiple policies named ${policyName}`);
  const existingId = policies.length ? needId(policies[0].id, 'bench policy') : null;

  const body = {
    name: policyName,
    enforcement: 'active',
    conditions: {
      workflow_path: {
        include: [
          '.github/workflows/bench.yml',
          '.github/workflows/bench-run.yml',
          '.github/workflows/bench-compare.yml',
          '.github/workflows/k6bench.yml',
          '.github/workflows/k6bench-run.yml',
          '.github/workflows/gpubench.yml',
          '.github/workflows/gpubench-run.yml',
        ],
        exclude: [],
      },
    },
    rules: [{
      type: 'restrict_actions_actors',
      parameters: { allowed_actors: [
        { id: ci, type: 'Team' },
        { id: org, type: 'Team' },
        { id: release, type: 'IntegrationInstallation' },
      ] },
    }],
  };
  const stored = await api(existingId ? `${policyPath}/${existingId}` : policyPath, {
    method: existingId ? 'PUT' : 'POST',
    body,
  });
  const id = existingId ?? needId(stored?.id, 'created bench policy');
  const { name, enforcement, conditions, rules } = await api(`${policyPath}/${id}`);
  return { name, enforcement, conditions, rules };
}

async function main() {
  console.log(JSON.stringify(await restrictDispatch(), null, 2));
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    await main();
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
