#!/usr/bin/env node
// Bumps the CI pipeline's pinned tool versions to upstream's latest stable
// GitHub releases. Driven by tools-bump.yml.
//
// Each tracked tool has a `<VAR>=<bare-semver>` line in
// .github/tool-versions.env. For each, this resolves the latest
// non-prerelease, non-draft release and rewrites the pin in place.
// A tool installed from a release binary also has a `<VAR>=<sha256>` line,
// which is rewritten from the checksums file published with that release.
//
// The pins live in that .env file rather than a workflow because the bump
// PR is pushed with an octo-sts token (.github/chainguard/tools-bump.sts.yaml)
// that is granted contents and pull_requests write but not `workflows`, and
// GitHub refuses changes under .github/workflows/ without that permission.
//
// Every version is validated as bare numeric semver before it is written.
// tool-versions.env is `source`d by coverage.yml and appended to $GITHUB_ENV
// by other workflows, and bump PRs trigger CI automatically, so an upstream
// tag carrying shell syntax must never reach the file.
//
// Tracked tools:
//   WASM_TOOLS_VERSION ← bytecodealliance/wasm-tools
//   PROTOC_VERSION     ← protocolbuffers/protobuf
//   CARGO_LLVM_COV_VERSION ← taiki-e/cargo-llvm-cov
//   GOBCO_VERSION ← rillig/gobco
//   OSV_SCANNER_VERSION, OSV_SCANNER_SHA256 ← google/osv-scanner
//
// Usage: node bump-tool-versions.mjs [path-to-versions.env]
//   Defaults to .github/tool-versions.env; the optional arg exists so
//   the script can be exercised against a copy without touching the real file.
//
// Env:
//   GH_TOKEN / GITHUB_TOKEN   optional; raises the GitHub API rate limit.
//   GITHUB_OUTPUT             required; receives the step outputs.
//
// Outputs (to $GITHUB_OUTPUT):
//   changed=true|false
//   body=<markdown bullet list of the bumps, one per changed tool>
//
// Fails loudly if a release can't be resolved or a pin line is missing —
// a silent no-op would let a tool quietly rot at an old version.

import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const TOOLS = [
  {
    var: 'OSV_SCANNER_VERSION',
    repo: 'google/osv-scanner',
    name: 'osv-scanner',
    checksum: {
      var: 'OSV_SCANNER_SHA256',
      sumsAsset: 'osv-scanner_SHA256SUMS',
      asset: 'osv-scanner_linux_amd64',
    },
  },
  {
    var: 'GOBCO_VERSION',
    repo: 'rillig/gobco',
    name: 'gobco',
  },
  {
    var: 'CARGO_LLVM_COV_VERSION',
    repo: 'taiki-e/cargo-llvm-cov',
    name: 'cargo-llvm-cov',
  },
  {
    var: 'WASM_TOOLS_VERSION',
    repo: 'bytecodealliance/wasm-tools',
    name: 'wasm-tools',
  },
  {
    var: 'PROTOC_VERSION',
    repo: 'protocolbuffers/protobuf',
    name: 'protoc',
  },
];

// Bare numeric versions only: MAJOR.MINOR or MAJOR.MINOR.PATCH. protoc
// uses the two-part form (e.g. 36.2); the other tools use three parts.
const VERSION_RE = /^\d+\.\d+(\.\d+)?$/;

// Strips one leading `v` from an upstream release tag and returns the bare
// version, or throws if what remains is not a plain numeric version.
export function parseReleaseTag(repo, tag) {
  if (typeof tag !== 'string') {
    throw new Error(`release tag for ${repo} is not a string`);
  }
  const version = tag.replace(/^v/, '');
  if (!VERSION_RE.test(version)) {
    throw new Error(
      `refusing release tag ${JSON.stringify(tag)} for ${repo}: ` +
        'expected MAJOR.MINOR or MAJOR.MINOR.PATCH with an optional leading v',
    );
  }
  return version;
}

// Returns the SHA-256 for `asset` from a `sha256sum`-format checksums
// file, or throws if the asset is missing, listed twice, or its hash is not
// 64 lowercase hex characters. The hash is written to tool-versions.env,
// so it gets the same validation as a version.
export function parseChecksum(sums, asset) {
  if (typeof sums !== 'string') {
    throw new Error(`checksums for ${asset} are not a string`);
  }
  const hashes = sums
    .split('\n')
    .map((line) => line.trim().match(/^(\S+)\s+\*?(\S+)$/))
    .filter((match) => match && match[2] === asset)
    .map((match) => match[1]);
  if (hashes.length !== 1) {
    throw new Error(`expected one checksum for ${asset}, found ${hashes.length}`);
  }
  if (!/^[0-9a-f]{64}$/.test(hashes[0])) {
    throw new Error(`refusing checksum ${JSON.stringify(hashes[0])} for ${asset}: expected a SHA-256`);
  }
  return hashes[0];
}

// `releases/latest` returns the most recent non-prerelease, non-draft
// release. Strip the leading `v` to match wit.yml's bare-semver format.
async function latestVersion(repo, token) {
  const res = await fetch(`https://api.github.com/repos/${repo}/releases/latest`, {
    headers: {
      Accept: 'application/vnd.github+json',
      'User-Agent': 'wasmcloud-wit-tools-bump',
      'X-GitHub-Api-Version': '2022-11-28',
      ...(token ? { Authorization: `Bearer ${token}` } : {}),
    },
  });
  if (!res.ok) {
    throw new Error(`GitHub API ${res.status} ${res.statusText} for ${repo}/releases/latest`);
  }
  const { tag_name: tag } = await res.json();
  if (!tag) {
    throw new Error(`no tag_name in latest release for ${repo}`);
  }
  return { tag, version: parseReleaseTag(repo, tag) };
}

// Downloads a release's checksums file and returns the hash for one asset.
async function releaseChecksum(repo, tag, { sumsAsset, asset }) {
  const url = `https://github.com/${repo}/releases/download/${tag}/${sumsAsset}`;
  const res = await fetch(url, {
    headers: { 'User-Agent': 'wasmcloud-wit-tools-bump' },
  });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status} ${res.statusText} for ${url}`);
  }
  return parseChecksum(await res.text(), asset);
}

// Matches a `NAME=<value>` pin line in the versions .env file. The value
// runs to end-of-line (no quotes); if the file format changes, update this.
function pinRe(name) {
  return new RegExp(`^(${name}=)(\\S+)$`, 'm');
}

async function main() {
  const file = process.argv[2] ?? '.github/tool-versions.env';

  const githubOutput = process.env.GITHUB_OUTPUT;
  if (!githubOutput) {
    console.error('GITHUB_OUTPUT env var is not set');
    process.exit(1);
  }

  const token = process.env.GH_TOKEN ?? process.env.GITHUB_TOKEN;

  let content = readFileSync(file, 'utf8');
  const bumps = [];

  for (const tool of TOOLS) {
    const re = pinRe(tool.var);
    const match = content.match(re);
    if (!match) {
      console.error(`no '${tool.var}:' pin found in ${file}`);
      process.exit(1);
    }
    const current = match[2];
    const { tag, version: latest } = await latestVersion(tool.repo, token);
    if (current === latest) {
      console.log(`${tool.name} is already at ${latest} — nothing to do`);
      continue;
    }
    content = content.replace(re, `$1${latest}`);
    if (tool.checksum) {
      const hashRe = pinRe(tool.checksum.var);
      if (!hashRe.test(content)) {
        console.error(`no '${tool.checksum.var}:' pin found in ${file}`);
        process.exit(1);
      }
      const hash = await releaseChecksum(tool.repo, tag, tool.checksum);
      content = content.replace(hashRe, `$1${hash}`);
    }
    bumps.push(
      `- ${tool.name} \`${current}\` → \`${latest}\` ` +
        `([release notes](https://github.com/${tool.repo}/releases/tag/${tag}))`,
    );
    console.log(`${tool.name} ${current} → ${latest}`);
  }

  const changed = bumps.length > 0;
  if (changed) {
    writeFileSync(file, content);
  }

  // Multiline output uses GitHub's heredoc form so the body's newlines
  // survive into the PR title/body. The delimiter cannot appear in the body.
  const body = bumps.join('\n');
  appendFileSync(githubOutput, `changed=${changed}\n`);
  appendFileSync(githubOutput, `body<<TOOLS_BUMP_EOF\n${body}\nTOOLS_BUMP_EOF\n`);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main();
}
