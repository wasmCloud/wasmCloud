import assert from 'node:assert/strict';
import test from 'node:test';

import { parseChecksum, parseReleaseTag } from './bump-tool-versions.mjs';

test('accepts the tag formats the tracked tools publish', () => {
  // wasm-tools, cargo-llvm-cov and gobco use vMAJOR.MINOR.PATCH.
  assert.equal(parseReleaseTag('bytecodealliance/wasm-tools', 'v1.262.0'), '1.262.0');
  assert.equal(parseReleaseTag('taiki-e/cargo-llvm-cov', 'v0.9.1'), '0.9.1');
  assert.equal(parseReleaseTag('rillig/gobco', 'v1.3.4'), '1.3.4');
  // protobuf uses vMAJOR.MINOR.
  assert.equal(parseReleaseTag('protocolbuffers/protobuf', 'v36.2'), '36.2');
});

test('accepts a bare version without a leading v', () => {
  assert.equal(parseReleaseTag('example/tool', '1.2.3'), '1.2.3');
});

test('rejects tags that could inject shell or env syntax', () => {
  for (const tag of [
    '1.2$(curl https://example.invalid)',
    'v1.2.3`id`',
    '1.2.3;rm -rf /',
    '1.2.3\nEVIL=1',
    '1.2.3 ',
    '"1.2.3"',
    '1.2.3$IFS',
  ]) {
    assert.throws(() => parseReleaseTag('example/tool', tag), /refusing release tag/, tag);
  }
});

test('rejects non-numeric and malformed versions', () => {
  for (const tag of [
    '',
    'v',
    '1',
    'v1',
    '1.2.3.4',
    '1.2.3-rc.1',
    '1.2.3+build',
    'vv1.2.3',
    'release-1.2.3',
    '1..2',
    'latest',
  ]) {
    assert.throws(() => parseReleaseTag('example/tool', tag), /refusing release tag/, tag);
  }
});

test('rejects a missing or non-string tag', () => {
  assert.throws(() => parseReleaseTag('example/tool', undefined), /not a string/);
  assert.throws(() => parseReleaseTag('example/tool', 123), /not a string/);
});

const HASH = 'fb7dab19a8bd9bbe5c3189f09d4b7ee1820c9553a23bac202648a56efd2f6ee8';

test('picks the asset hash out of a sha256sum checksums file', () => {
  const sums = [
    `b8420d5485ba792626315f1bf9a5a2046e971d38eea75bf9090c38852dbc3b1b  osv-scanner_darwin_amd64`,
    `${HASH}  osv-scanner_linux_amd64`,
    `983d22fbad9724514e3fcc6acc83b5fa64c5ffa6b0d9f510028f22c1b223ff81  osv-scanner_linux_arm64`,
    '',
  ].join('\n');
  assert.equal(parseChecksum(sums, 'osv-scanner_linux_amd64'), HASH);
  // Binary-mode entries mark the file name with `*`.
  assert.equal(parseChecksum(`${HASH} *osv-scanner_linux_amd64\n`, 'osv-scanner_linux_amd64'), HASH);
});

test('rejects a missing or duplicated asset', () => {
  assert.throws(() => parseChecksum(`${HASH}  osv-scanner_linux_arm64\n`, 'osv-scanner_linux_amd64'), /found 0/);
  assert.throws(
    () => parseChecksum(`${HASH}  osv-scanner_linux_amd64\n${HASH}  osv-scanner_linux_amd64\n`, 'osv-scanner_linux_amd64'),
    /found 2/,
  );
  assert.throws(() => parseChecksum(undefined, 'osv-scanner_linux_amd64'), /not a string/);
});

test('rejects anything but a lowercase SHA-256', () => {
  for (const hash of [
    HASH.slice(1),
    `${HASH}0`,
    HASH.toUpperCase(),
    `${HASH.slice(0, 63)}g`,
    '$(curl${IFS}example.invalid)',
  ]) {
    assert.throws(
      () => parseChecksum(`${hash}  osv-scanner_linux_amd64\n`, 'osv-scanner_linux_amd64'),
      /refusing checksum/,
      hash,
    );
  }
});
