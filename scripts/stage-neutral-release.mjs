#!/usr/bin/env node
/**
 * Stage engine-neutral `kikidive` (`--no-default-features`) release bundles in
 * `<version>/<target>/` layout, stage co-sourced `kiki-dive` plugin bundles,
 * and emit platform SHA-256 digest manifests (`SHA256SUMS-neutral` +
 * `neutral-assets-manifest.json`) consumed by `kiki-dive` `installPrerequisite`
 * and Kiki TS `apps/kimi-code/scripts/native/assets.mjs`.
 */

import { createHash } from 'node:crypto';
import { copyFile, cp, mkdir, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

export const NATIVE_ASSET_MANIFEST_VERSION = 2;
const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const DEFAULT_PLUGIN_DIR = path.join(REPO_ROOT, 'integrations', 'kiki-dive');

// Matches the 5 real CI targets built in `.github/workflows/release.yml` (`build-neutral`).
export const NEUTRAL_TARGET_META = Object.freeze({
  'x86_64-unknown-linux-gnu': { platform: 'linux', arch: 'x64', bin: 'kikidive', format: 'tar.gz' },
  'aarch64-unknown-linux-gnu': { platform: 'linux', arch: 'arm64', bin: 'kikidive', format: 'tar.gz' },
  'aarch64-apple-darwin': { platform: 'darwin', arch: 'arm64', bin: 'kikidive', format: 'tar.gz' },
  'x86_64-apple-darwin': { platform: 'darwin', arch: 'x64', bin: 'kikidive', format: 'tar.gz' },
  'x86_64-pc-windows-msvc': { platform: 'win32', arch: 'x64', bin: 'kikidive.exe', format: 'zip' },
});

const PLUGIN_STAGE_ROOT_FILES = Object.freeze([
  'kimi.plugin.json',
  'entry.mjs',
  'panel.html',
  'icon.svg',
  'LICENSE',
  'README.md',
  'package.json',
]);

const PLUGIN_STAGE_DIRS = Object.freeze(['lib', 'preview', 'skills']);

function sha256Hex(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

export async function readWorkspaceCliVersion(repoRoot = REPO_ROOT) {
  const toml = await readFile(path.join(repoRoot, 'apps', 'kiki-dive-cli', 'Cargo.toml'), 'utf8');
  const match = /^version\s*=\s*"([^"]+)"/m.exec(toml);
  if (!match) throw new Error('Unable to parse kiki-dive-cli version from Cargo.toml');
  return match[1];
}

export async function readPluginManifestMeta(pluginDir = DEFAULT_PLUGIN_DIR) {
  const raw = JSON.parse(await readFile(path.join(pluginDir, 'kimi.plugin.json'), 'utf8'));
  return {
    id: String(raw.id || 'kiki-dive'),
    version: String(raw.version || '0.0.0'),
    minKikiVersion: String(raw?.engines?.kiki || raw?.['x-kiki']?.engines?.kiki || '^0.4.0'),
    prerequisiteVersion: String(raw?.['x-kiki']?.prerequisites?.items?.[0]?.version || ''),
  };
}

export async function stagePluginBundle({
  pluginDir = DEFAULT_PLUGIN_DIR,
  outDir,
}) {
  const meta = await readPluginManifestMeta(pluginDir);
  const stageDir = path.join(outDir, meta.id);
  await rm(stageDir, { recursive: true, force: true });
  await mkdir(stageDir, { recursive: true });

  for (const name of PLUGIN_STAGE_ROOT_FILES) {
    const src = path.join(pluginDir, name);
    const st = await stat(src).catch(() => null);
    if (!st?.isFile()) {
      if (name === 'README.md' || name === 'LICENSE') continue;
      throw new Error(`Missing required plugin file: ${src}`);
    }
    await copyFile(src, path.join(stageDir, name));
  }
  for (const dirName of PLUGIN_STAGE_DIRS) {
    await cp(path.join(pluginDir, dirName), path.join(stageDir, dirName), { recursive: true });
  }
  return { stageDir, meta };
}

export async function stageNeutralBundle({
  version,
  target,
  binaryPath,
  scrcpyAssetsDir,
  outDir,
  repoRoot = REPO_ROOT,
}) {
  const meta = NEUTRAL_TARGET_META[target];
  if (!meta) {
    throw new Error(`Unsupported neutral target triple: ${target}`);
  }
  const bundleDir = path.join(outDir, version, target);
  await rm(bundleDir, { recursive: true, force: true });
  await mkdir(path.join(bundleDir, 'assets'), { recursive: true });

  const binStat = await stat(binaryPath);
  if (!binStat.isFile() || binStat.size === 0) {
    throw new Error(`Neutral binary missing or empty: ${binaryPath}`);
  }
  await copyFile(binaryPath, path.join(bundleDir, meta.bin));

  // Copy verified scrcpy v4.0 assets (required for Android device control without full desktop bundle)
  const requiredAssets = ['scrcpy-server-v4.0.jar', 'manifest.json', 'scrcpy-server-LICENSE'];
  for (const name of requiredAssets) {
    const src = path.join(scrcpyAssetsDir, name);
    const st = await stat(src);
    if (!st.isFile() || st.size === 0) {
      throw new Error(`Missing required scrcpy asset: ${src}`);
    }
    await copyFile(src, path.join(bundleDir, 'assets', name));
  }

  for (const docName of ['LICENSE-MIT', 'LICENSE-APACHE', 'NOTICE']) {
    const src = path.join(repoRoot, docName);
    try {
      const st = await stat(src);
      if (st.isFile()) {
        await copyFile(src, path.join(bundleDir, docName));
      }
    } catch {}
  }

  return {
    bundleDir,
    binary: path.join(bundleDir, meta.bin),
    target,
    version,
  };
}

export async function buildNeutralDigestIndex({
  version,
  artifactsDir,
  outManifestPath,
  outSumsPath,
  pluginDir = DEFAULT_PLUGIN_DIR,
  minPluginVersion = '',
}) {
  const allFiles = (await readdir(artifactsDir)).sort();
  const files = allFiles.filter(
    (name) => name.startsWith('kikidive-neutral-') && (name.endsWith('.tar.gz') || name.endsWith('.zip')),
  );

  const targets = {};
  const sumLines = [];

  for (const fileName of files) {
    const fullPath = path.join(artifactsDir, fileName);
    const bytes = await readFile(fullPath);
    const digest = sha256Hex(bytes);
    const matchedTriple = Object.keys(NEUTRAL_TARGET_META).find((triple) => (
      fileName === `kikidive-neutral-${triple}.${NEUTRAL_TARGET_META[triple].format}`
    ));
    if (!matchedTriple) continue;
    const meta = NEUTRAL_TARGET_META[matchedTriple];
    sumLines.push(`${digest}  ${fileName}`);
    targets[matchedTriple] = {
      target: matchedTriple,
      platform: meta.platform,
      arch: meta.arch,
      archive: fileName,
      format: meta.format,
      binary: meta.bin,
      bundlePath: `${version}/${matchedTriple}`,
      runtimeAssetKey: `native/${matchedTriple}/runtime/${meta.bin}`,
      requiredAssets: ['assets/scrcpy-server-v4.0.jar'],
      sha256: digest,
      bytes: bytes.byteLength,
    };
  }

  const pluginMeta = await readPluginManifestMeta(pluginDir);
  const resolvedMinPluginVersion = minPluginVersion || pluginMeta.version;

  let pluginPackage = null;
  const pluginZipName = allFiles.find((name) => /^kiki-dive-plugin-.*\.zip$/i.test(name));
  if (pluginZipName) {
    const zipBytes = await readFile(path.join(artifactsDir, pluginZipName));
    const zipDigest = sha256Hex(zipBytes);
    sumLines.push(`${zipDigest}  ${pluginZipName}`);
    pluginPackage = {
      id: pluginMeta.id,
      version: pluginMeta.version,
      minKikiVersion: pluginMeta.minKikiVersion,
      archive: pluginZipName,
      sha256: zipDigest,
      bytes: zipBytes.byteLength,
    };
  }

  const manifest = {
    manifestVersion: NATIVE_ASSET_MANIFEST_VERSION,
    product: 'kiki-dive',
    line: 'engine-neutral',
    version,
    minPluginVersion: resolvedMinPluginVersion,
    pluginVersion: pluginMeta.version,
    ...(pluginPackage ? { plugin: pluginPackage } : {}),
    cargoFlags: ['--release', '--locked', '-p', 'kiki-dive-cli', '--bin', 'kikidive', '--no-default-features'],
    features: [],
    protocols: {
      mainIpc: 2,
      deviceIpc: 1,
      screenMedia: 2,
    },
    targets,
  };

  if (outSumsPath) {
    await writeFile(outSumsPath, sumLines.length > 0 ? `${sumLines.join('\n')}\n` : '', 'utf8');
  }
  if (outManifestPath) {
    await writeFile(outManifestPath, `${JSON.stringify(manifest, null, 2)}\n`, 'utf8');
  }
  return { manifest, sumLines };
}

async function main() {
  const { values: args } = parseArgs({
    args: process.argv.slice(2),
    strict: true,
    options: {
      stage: { type: 'boolean', default: false },
      'stage-plugin': { type: 'boolean', default: false },
      index: { type: 'boolean', default: false },
      version: { type: 'string' },
      target: { type: 'string' },
      bin: { type: 'string' },
      'scrcpy-dir': { type: 'string' },
      'plugin-dir': { type: 'string' },
      'min-plugin-version': { type: 'string' },
      out: { type: 'string' },
      'artifacts-dir': { type: 'string' },
      'out-manifest': { type: 'string' },
      'out-sums': { type: 'string' },
    },
  });

  const version = typeof args.version === 'string' && args.version.trim()
    ? args.version.trim().replace(/^v/, '')
    : await readWorkspaceCliVersion();

  if (args.stage) {
    if (!args.target || !args.bin || !args['scrcpy-dir'] || !args.out) {
      throw new Error('Usage: --stage --target <triple> --bin <path> --scrcpy-dir <dir> --out <dir> [--version <ver>]');
    }
    const res = await stageNeutralBundle({
      version,
      target: args.target,
      binaryPath: path.resolve(args.bin),
      scrcpyAssetsDir: path.resolve(args['scrcpy-dir']),
      outDir: path.resolve(args.out),
    });
    process.stdout.write(`Staged engine-neutral bundle: ${res.bundleDir}\n`);
    return;
  }

  if (args['stage-plugin']) {
    if (!args.out) {
      throw new Error('Usage: --stage-plugin --out <dir> [--plugin-dir <dir>]');
    }
    const res = await stagePluginBundle({
      pluginDir: args['plugin-dir'] ? path.resolve(args['plugin-dir']) : DEFAULT_PLUGIN_DIR,
      outDir: path.resolve(args.out),
    });
    process.stdout.write(`Staged kiki-dive plugin bundle (${res.meta.version}): ${res.stageDir}\n`);
    return;
  }

  if (args.index) {
    if (!args['artifacts-dir']) {
      throw new Error('Usage: --index --artifacts-dir <dir> [--out-manifest <path>] [--out-sums <path>] [--version <ver>] [--min-plugin-version <ver>]');
    }
    const artifactsDir = path.resolve(args['artifacts-dir']);
    const outManifestPath = args['out-manifest']
      ? path.resolve(args['out-manifest'])
      : path.join(artifactsDir, 'neutral-assets-manifest.json');
    const outSumsPath = args['out-sums']
      ? path.resolve(args['out-sums'])
      : path.join(artifactsDir, 'SHA256SUMS-neutral');
    const res = await buildNeutralDigestIndex({
      version,
      artifactsDir,
      outManifestPath,
      outSumsPath,
      pluginDir: args['plugin-dir'] ? path.resolve(args['plugin-dir']) : DEFAULT_PLUGIN_DIR,
      minPluginVersion: args['min-plugin-version'] || '',
    });
    process.stdout.write(`Indexed ${Object.keys(res.manifest.targets).length} engine-neutral archives -> ${outManifestPath}\n`);
    return;
  }

  throw new Error('Specify --stage, --stage-plugin, or --index');
}

const isDirectRun = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  main().catch((err) => {
    process.stderr.write(`${err?.message || String(err)}\n`);
    process.exit(1);
  });
}
