import { afterEach, test } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { generateCompatibleManifest } from './package-compatible-omp.mjs';

const directories = [];
afterEach(async () => { await Promise.all(directories.splice(0).map(path => rm(path, { recursive: true, force: true }))); });
async function fixture() {
  const directory = await mkdtemp(join(tmpdir(), 'ojak-compatible-package-'));
  directories.push(directory);
  await writeFile(join(directory, 'omp-v2-darwin-arm64'), Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 1]));
  await writeFile(join(directory, 'omp-v2-windows-x64.exe'), Buffer.from([0x4d, 0x5a, 2, 3, 4, 5]));
  await writeFile(join(directory, 'omp-v2-linux-x64'), Buffer.from([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1, 0, 0x3e]));
  await writeFile(join(directory, 'omp-v2-linux-arm64'), Buffer.from([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1, 0, 0xb7]));
  return directory;
}
test('manifest binds every exact asset byte streams and the compatible version', async () => {
  const directory = await fixture();
  const result = await generateCompatibleManifest(directory, '18.12.0-ojak.2');
  assert.deepEqual(JSON.parse(await readFile(join(directory, 'omp-compatible-v2.json'), 'utf8')), result);
  assert.equal(result.schemaVersion, 2);
  assert.equal(result.admissionProtocol, 1);
  assert.equal(result.minimumOjakService, '0.22.2');
  assert.equal(result.version, '18.12.0-ojak.2');
  for (const [platform, asset] of [['darwin-arm64', 'omp-v2-darwin-arm64'], ['win32-x64', 'omp-v2-windows-x64.exe'], ['linux-x64', 'omp-v2-linux-x64'], ['linux-arm64', 'omp-v2-linux-arm64']]) {
    const bytes = await readFile(join(directory, asset));
    assert.deepEqual(result.platforms[platform], { asset, size: bytes.length, sha256: createHash('sha256').update(bytes).digest('hex') });
  }
});
test('a missing platform build refuses the manifest instead of producing a partial release', async () => {
  for (const asset of ['omp-v2-windows-x64.exe', 'omp-v2-linux-x64', 'omp-v2-linux-arm64']) {
    const directory = await fixture();
    await rm(join(directory, asset));
    await assert.rejects(generateCompatibleManifest(directory, '18.12.0-ojak.2'), /ENOENT/);
    await assert.rejects(readFile(join(directory, 'omp-compatible-v2.json')), /ENOENT/);
  }
});
test('empty binary and upstream or unrelated prerelease versions cannot be packaged', async () => {
  const directory = await fixture();
  for (const version of ['18.12.0', '18.12.0-canary.1', '18.12.0-ojak.0', '018.12.0-ojak.2']) {
    await assert.rejects(generateCompatibleManifest(directory, version), /Invalid compatible fork version/);
  }
  await writeFile(join(directory, 'omp-v2-darwin-arm64'), '');
  await assert.rejects(generateCompatibleManifest(directory, '18.12.0-ojak.2'), /Invalid compatible binary/);
  await assert.rejects(readFile(join(directory, 'omp-compatible-v2.json')), /ENOENT/);
});
test('manifest never names the unversioned assets deployed 18.12 updaters would install', async () => {
  const directory = await fixture();
  const result = await generateCompatibleManifest(directory, '18.15.0-ojak.2');
  assert.deepEqual(Object.values(result.platforms).map(entry => entry.asset), ['omp-v2-darwin-arm64', 'omp-v2-windows-x64.exe', 'omp-v2-linux-x64', 'omp-v2-linux-arm64']);
  await assert.rejects(readFile(join(directory, 'omp-compatible.json')), /ENOENT/);
  assert.doesNotMatch(JSON.stringify(result), /"omp-(darwin-arm64|windows-x64\.exe|linux-x64|linux-arm64)"/);
});
