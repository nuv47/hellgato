import assert from 'node:assert/strict';
import { cpSync, existsSync, mkdirSync, rmSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { inspectAdapterPackage, readAdapterPackage } from '../../apps/stream-dog/node/frame-adapter-package.mjs';

const root = fileURLToPath(new URL('../../', import.meta.url));
const adapterRoot = resolve(root, 'adapters/mirabox-n1-rust');
const defaultBinary = resolve(adapterRoot, 'target/release/HellgatoMiraboxN1Worker.exe');
const defaultOutput = resolve(root, 'dist/mirabox-n1');

const args = process.argv.slice(2);
const option = name => (args.includes(name) ? args[args.indexOf(name) + 1] : undefined);
const binaryPath = resolve(option('--binary') ?? defaultBinary);
const outputDir = resolve(option('--output') ?? defaultOutput);
const workDir = resolve(root, 'work/pack-mirabox-n1');

if (!existsSync(binaryPath)) {
  throw new Error(`Compiled worker binary not found: ${binaryPath}`);
}

mkdirSync(outputDir, { recursive: true });
rmSync(workDir, { recursive: true, force: true });

const packages = [
  { profile: 'mk2', metadata: 'metadata/mk2.json', archive: 'MiraboxN1-15Key-0.1.0.hga' },
  { profile: 'plus', metadata: 'metadata/plus.json', archive: 'MiraboxN1-Plus-0.1.0.hga' },
  { profile: 'xl', metadata: 'metadata/xl.json', archive: 'MiraboxN1-XL32-0.1.0.hga' },
];

const results = [];
for (const entry of packages) {
  const stageDir = resolve(workDir, entry.profile);
  mkdirSync(stageDir, { recursive: true });
  cpSync(binaryPath, resolve(stageDir, 'HellgatoMiraboxN1Worker.exe'));
  cpSync(resolve(root, 'LICENSE'), resolve(stageDir, 'LICENSE'));

  execFileSync(
    process.execPath,
    [resolve(root, 'scripts/stream-dog/create-adapter-manifest.mjs'), resolve(adapterRoot, entry.metadata), stageDir],
    { stdio: 'inherit' },
  );

  const outputArchive = resolve(outputDir, entry.archive);
  rmSync(outputArchive, { force: true });
  execFileSync(
    process.execPath,
    [resolve(root, 'scripts/stream-dog/pack-adapter.mjs'), stageDir, outputArchive],
    { stdio: 'inherit' },
  );

  const verified = inspectAdapterPackage(outputArchive);
  const parsed = readAdapterPackage(outputArchive);
  assert.ok(verified.supportsPlatform, `Unsupported platform for ${entry.archive}`);
  assert.equal(verified.dlls.length, 0, `Unexpected DLL in ${entry.archive}`);
  results.push({
    profile: entry.profile,
    archive: outputArchive,
    id: verified.id,
    version: verified.version,
    packageHash: verified.packageHash,
    files: parsed.files.size,
  });
}

rmSync(workDir, { recursive: true, force: true });
console.log(JSON.stringify({ packages: results }, null, 2));
