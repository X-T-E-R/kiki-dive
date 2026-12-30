import { createHash, randomUUID } from 'node:crypto';
import { createWriteStream } from 'node:fs';
import { chmod, lstat, mkdir, readFile, rename, rm } from 'node:fs/promises';
import path from 'node:path';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';

import { extractTar, yauzl } from './vendor/archive-libs.mjs';

export const PREREQUISITE_ID = 'kikidive';
export const PREREQUISITE_VERSION = '0.6.0';
export const PREREQUISITE_SETTING = 'managedCliBinaryPath';
export const DEFAULT_RELEASE_BASE_URL = 'https://github.com/X-T-E-R/kiki-dive/releases/download';
export const REQUIRED_SCRCPY_ASSET_REL = 'assets/scrcpy-server-v4.0.jar';
export const DEFAULT_DOWNLOAD_TIMEOUT_MS = 180_000;

/**
 * Engine-neutral `kikidive` target catalog matching the 5 real CI targets in
 * `.github/workflows/release.yml` (`build-neutral`). Additional targets published
 * in `neutral-assets-manifest.json` are discovered dynamically at install time.
 */
export const NEUTRAL_PLATFORM_TARGETS = Object.freeze({
  'win32/x64': Object.freeze({
    target: 'x86_64-pc-windows-msvc',
    archive: 'kikidive-neutral-x86_64-pc-windows-msvc.zip',
    format: 'zip',
    bin: 'kikidive.exe',
  }),
  'darwin/arm64': Object.freeze({
    target: 'aarch64-apple-darwin',
    archive: 'kikidive-neutral-aarch64-apple-darwin.tar.gz',
    format: 'tar.gz',
    bin: 'kikidive',
  }),
  'darwin/x64': Object.freeze({
    target: 'x86_64-apple-darwin',
    archive: 'kikidive-neutral-x86_64-apple-darwin.tar.gz',
    format: 'tar.gz',
    bin: 'kikidive',
  }),
  'linux/x64': Object.freeze({
    target: 'x86_64-unknown-linux-gnu',
    archive: 'kikidive-neutral-x86_64-unknown-linux-gnu.tar.gz',
    format: 'tar.gz',
    bin: 'kikidive',
  }),
  'linux/arm64': Object.freeze({
    target: 'aarch64-unknown-linux-gnu',
    archive: 'kikidive-neutral-aarch64-unknown-linux-gnu.tar.gz',
    format: 'tar.gz',
    bin: 'kikidive',
  }),
});

export function resolveNeutralTargetSpec(platform = process.platform, arch = process.arch, assetManifest = null) {
  if (assetManifest && typeof assetManifest === 'object' && assetManifest.targets && typeof assetManifest.targets === 'object') {
    for (const [triple, entry] of Object.entries(assetManifest.targets)) {
      if (entry && entry.platform === platform && entry.arch === arch) {
        return {
          target: entry.target || triple,
          archive: entry.archive || `kikidive-neutral-${triple}.${entry.format || (platform === 'win32' ? 'zip' : 'tar.gz')}`,
          format: entry.format || (platform === 'win32' ? 'zip' : 'tar.gz'),
          bin: entry.binary || (platform === 'win32' ? 'kikidive.exe' : 'kikidive'),
          sha256: typeof entry.sha256 === 'string' ? entry.sha256.trim().toLowerCase() : null,
          url: typeof entry.url === 'string' ? entry.url.trim() : null,
          path: typeof entry.path === 'string' ? entry.path.trim() : null,
          requiredAssets: Array.isArray(entry.requiredAssets) && entry.requiredAssets.length > 0
            ? entry.requiredAssets
            : [REQUIRED_SCRCPY_ASSET_REL],
        };
      }
    }
  }
  const key = `${platform}/${arch}`;
  const fallback = NEUTRAL_PLATFORM_TARGETS[key] || null;
  return fallback ? { ...fallback, requiredAssets: [REQUIRED_SCRCPY_ASSET_REL] } : null;
}

export function sha256Hex(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

export function parseSha256Sums(text) {
  const map = new Map();
  for (const rawLine of String(text || '').split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith('#')) continue;
    const match = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(line);
    if (!match) continue;
    const digest = match[1].toLowerCase();
    const name = match[2].trim().replace(/^\.\//, '').replaceAll('\\', '/');
    map.set(name, digest);
    const base = path.posix.basename(name);
    if (!map.has(base)) map.set(base, digest);
  }
  return map;
}

function isSafeArchiveEntryPath(rawName) {
  const clean = String(rawName || '').replaceAll('\\', '/').replace(/^\.\//, '');
  if (!clean || clean.startsWith('/') || /^[a-zA-Z]:/.test(clean) || clean.includes('\0')) {
    return false;
  }
  const parts = clean.split('/').filter(Boolean);
  if (parts.length === 0) return false;
  return parts.every((seg) => seg !== '..' && seg !== '.');
}

function combineSignalWithTimeout(signal, timeoutMs) {
  const signals = [];
  if (signal) signals.push(signal);
  if (Number.isFinite(timeoutMs) && timeoutMs > 0) {
    signals.push(AbortSignal.timeout(timeoutMs));
  }
  if (signals.length === 0) return undefined;
  if (signals.length === 1) return signals[0];
  return AbortSignal.any(signals);
}

async function fetchJsonManifest(url, { fetchFn, signal, timeoutMs }) {
  const resp = await fetchFn(url, { signal: combineSignalWithTimeout(signal, timeoutMs) });
  if (!resp?.ok) {
    throw new Error(`Failed to fetch release index ${url} (HTTP ${resp?.status ?? 'unknown'}).`);
  }
  const text = await resp.text();
  return JSON.parse(text);
}

async function streamUrlToFileAndSha256(url, destFile, { fetchFn, signal, timeoutMs }) {
  const resp = await fetchFn(url, { signal: combineSignalWithTimeout(signal, timeoutMs) });
  if (!resp?.ok) {
    throw new Error(`Failed to download ${url} (HTTP ${resp?.status ?? 'unknown'}).`);
  }
  const hash = createHash('sha256');
  if (resp.body && typeof resp.body.getReader === 'function') {
    const nodeReadable = Readable.fromWeb(resp.body);
    const ws = createWriteStream(destFile, { flags: 'wx' });
    nodeReadable.on('data', (chunk) => hash.update(chunk));
    await pipeline(nodeReadable, ws);
    return hash.digest('hex');
  }
  const buf = Buffer.from(await resp.arrayBuffer());
  hash.update(buf);
  await pipeline(Readable.from([buf]), createWriteStream(destFile, { flags: 'wx' }));
  return hash.digest('hex');
}

async function hashLocalFileSha256(filePath) {
  const { createReadStream } = await import('node:fs');
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(filePath)) {
    hash.update(chunk);
  }
  return hash.digest('hex');
}

/**
 * Extract a `.zip` archive using vendored `yauzl@3.3.0` via streaming reads,
 * rejecting symlinks, traversal paths, and non-regular entries.
 */
async function extractZipToDir(zipFilePath, destDir) {
  await mkdir(destDir, { recursive: true });
  return new Promise((resolve, reject) => {
    let settled = false;
    const done = (err) => {
      if (settled) return;
      settled = true;
      if (err) reject(err);
      else resolve();
    };
    yauzl.open(zipFilePath, { lazyEntries: true, decodeStrings: true }, (openErr, zipfile) => {
      if (openErr || !zipfile) {
        done(openErr || new Error(`Failed to open ZIP archive: ${zipFilePath}`));
        return;
      }
      const fail = (err) => {
        try { zipfile.close(); } catch {}
        done(err);
      };
      zipfile.on('error', fail);
      zipfile.on('end', () => done(null));
      zipfile.on('entry', (entry) => {
        if (settled) return;
        const normalized = String(entry.fileName || '').replaceAll('\\', '/');
        if (normalized.endsWith('/')) {
          zipfile.readEntry();
          return;
        }
        if (((entry.externalFileAttributes >>> 16) & 0o170000) === 0o120000) {
          fail(new Error(`Neutral archive contains forbidden symbolic link: ${entry.fileName}`));
          return;
        }
        if (!isSafeArchiveEntryPath(normalized)) {
          fail(new Error(`Neutral archive contains unsafe path: ${entry.fileName}`));
          return;
        }
        const outPath = path.resolve(destDir, normalized);
        const relCheck = path.relative(destDir, outPath);
        if (relCheck.startsWith('..') || path.isAbsolute(relCheck)) {
          fail(new Error(`Neutral archive path escaped staging root: ${entry.fileName}`));
          return;
        }
        zipfile.openReadStream(entry, (streamErr, readStream) => {
          if (streamErr || !readStream) {
            fail(streamErr || new Error(`Unable to stream ZIP entry: ${entry.fileName}`));
            return;
          }
          mkdir(path.dirname(outPath), { recursive: true })
            .then(() => pipeline(readStream, createWriteStream(outPath, { flags: 'wx' })))
            .then(() => {
              if (!settled) zipfile.readEntry();
            })
            .catch(fail);
        });
      });
      zipfile.readEntry();
    });
  });
}

/**
 * Extract a `.tar.gz` archive using vendored `tar@7.5.22` (`tar.x` with `strict: true`,
 * `preservePaths: false`, and strict file-type/path filtering).
 */
async function extractTarGzToDir(tarFilePath, destDir) {
  await mkdir(destDir, { recursive: true });
  await extractTar({
    file: tarFilePath,
    cwd: destDir,
    strict: true,
    preservePaths: false,
    filter(entryPath, entry) {
      const clean = String(entryPath || '').replaceAll('\\', '/').replace(/^\.\//, '');
      const type = entry && 'type' in entry ? entry.type : undefined;
      if (type === 'Directory') {
        if (!clean || clean === '.' || clean === './') return true;
        if (!isSafeArchiveEntryPath(clean.replace(/\/+$/, ''))) {
          throw new Error(`Neutral tar archive contains unsafe directory: ${entryPath}`);
        }
        return true;
      }
      if (type !== 'File') {
        throw new Error(`Neutral tar archive contains disallowed entry type "${String(type)}": ${entryPath}`);
      }
      if (!isSafeArchiveEntryPath(clean)) {
        throw new Error(`Neutral tar archive contains unsafe path: ${entryPath}`);
      }
      return true;
    },
  });
}

async function pathExists(p) {
  try {
    await lstat(p);
    return true;
  } catch (err) {
    if (err?.code === 'ENOENT') return false;
    throw err;
  }
}

async function loadReleaseIndex({
  version,
  env,
  fetchFn,
  localAssetDir,
  assetManifest,
  releaseBaseUrl,
  signal,
  timeoutMs,
}) {
  if (assetManifest && typeof assetManifest === 'object') {
    return { manifest: assetManifest, effectiveLocalDir: localAssetDir || env?.KIKI_DIVE_PREREQUISITE_ASSET_DIR || '' };
  }
  const effectiveLocalDir = (typeof localAssetDir === 'string' && localAssetDir.trim())
    ? localAssetDir.trim()
    : (typeof env?.KIKI_DIVE_PREREQUISITE_ASSET_DIR === 'string' ? env.KIKI_DIVE_PREREQUISITE_ASSET_DIR.trim() : '');

  if (effectiveLocalDir) {
    const manifestPath = path.join(effectiveLocalDir, 'neutral-assets-manifest.json');
    try {
      const parsed = JSON.parse(await readFile(manifestPath, 'utf8'));
      return { manifest: parsed, effectiveLocalDir };
    } catch (err) {
      if (err?.code !== 'ENOENT') {
        throw new Error(`Invalid local neutral-assets-manifest.json at "${manifestPath}": ${err.message}`, { cause: err });
      }
      return { manifest: null, effectiveLocalDir };
    }
  }

  const baseUrl = (typeof releaseBaseUrl === 'string' && releaseBaseUrl.trim())
    ? releaseBaseUrl.trim().replace(/\/+$/, '')
    : (typeof env?.KIKI_DIVE_RELEASE_BASE_URL === 'string' && env.KIKI_DIVE_RELEASE_BASE_URL.trim()
        ? env.KIKI_DIVE_RELEASE_BASE_URL.trim().replace(/\/+$/, '')
        : DEFAULT_RELEASE_BASE_URL);
  const manifestUrl = `${baseUrl}/v${version}/neutral-assets-manifest.json`;
  const manifest = await fetchJsonManifest(manifestUrl, { fetchFn, signal, timeoutMs });
  return { manifest, effectiveLocalDir: '', tagPrefix: `${baseUrl}/v${version}` };
}

export async function installKikiDivePrerequisite(
  { consent, destination, version = PREREQUISITE_VERSION } = {},
  {
    fetchFn = fetch,
    platform = process.platform,
    arch = process.arch,
    env = process.env,
    localAssetDir = '',
    assetManifest = null,
    checksums = null,
    releaseBaseUrl = '',
    timeoutMs = DEFAULT_DOWNLOAD_TIMEOUT_MS,
    signal = null,
    _onBeforeBinarySwap = null,
  } = {},
) {
  if (consent !== true) {
    throw new Error('Choose Install to allow downloading and installing the Kiki Dive runtime.');
  }
  if (typeof destination !== 'string' || !path.isAbsolute(destination)) {
    throw new Error('Installer destination must be an absolute path.');
  }
  signal?.throwIfAborted?.();

  const { manifest, effectiveLocalDir, tagPrefix } = await loadReleaseIndex({
    version,
    env,
    fetchFn,
    localAssetDir,
    assetManifest,
    releaseBaseUrl,
    signal,
    timeoutMs,
  });

  if (manifest?.version && manifest.version !== version) throw new Error('Neutral archive version mismatch.');
  const spec = resolveNeutralTargetSpec(platform, arch, manifest);
  if (!spec) {
    throw new Error(`Automatic Kiki Dive installation is unavailable on ${platform}/${arch}. Configure cliBinaryPath to an existing kikidive executable.`);
  }

  if (![version, spec.target, spec.bin, spec.archive].every(name => isSafeArchiveEntryPath(name) && path.basename(name) === name)) {
    throw new Error('Invalid release index paths.');
  }
  let expectedSha256 = spec.sha256 || null;
  if (!expectedSha256 && checksums) {
    const raw = checksums instanceof Map
      ? (checksums.get(spec.archive) || checksums.get(spec.target))
      : (checksums[spec.archive] || checksums[spec.target]);
    if (typeof raw === 'string' && /^[0-9a-fA-F]{64}$/.test(raw.trim())) {
      expectedSha256 = raw.trim().toLowerCase();
    }
  }
  if (!expectedSha256 && effectiveLocalDir) {
    const sumsPath = path.join(effectiveLocalDir, 'SHA256SUMS-neutral');
    try {
      const parsed = parseSha256Sums(await readFile(sumsPath, 'utf8'));
      expectedSha256 = parsed.get(spec.archive) || parsed.get(`${version}/${spec.target}/${spec.archive}`) || null;
    } catch (err) {
      if (err?.code !== 'ENOENT') throw err;
    }
  }
  if (!expectedSha256) {
    throw new Error(`Missing verified SHA-256 digest for "${spec.archive}" (v${version}). Refusing unverified installation.`);
  }

  const destDir = path.dirname(destination);
  await mkdir(destDir, { recursive: true });
  const runTag = `${process.pid}.${randomUUID()}`;
  const stagingDir = path.join(destDir, `.kikidive-staging.${runTag}`);
  const backupDir = path.join(destDir, `.kikidive-backup.${runTag}`);
  const destAssetsDir = path.join(destDir, 'assets');

  let hadPrevBin = false;
  let hadPrevAssets = false;
  let assetsSwapped = false;
  let binSwapped = false;

  try {
    await mkdir(stagingDir, { recursive: true });
    let archivePath = '';
    let actualSha256 = '';

    if (effectiveLocalDir) {
      const localCandidates = [
        ...(spec.path ? [path.isAbsolute(spec.path) ? spec.path : path.join(effectiveLocalDir, spec.path)] : []),
        path.join(effectiveLocalDir, version, spec.target, spec.archive),
        path.join(effectiveLocalDir, spec.archive),
      ];
      for (const cand of localCandidates) {
        if (await pathExists(cand)) {
          archivePath = cand;
          break;
        }
      }
      if (!archivePath) {
        throw new Error(`Offline neutral archive "${spec.archive}" not found in "${effectiveLocalDir}".`);
      }
      actualSha256 = await hashLocalFileSha256(archivePath);
    } else {
      const baseUrl = (typeof releaseBaseUrl === 'string' && releaseBaseUrl.trim())
        ? releaseBaseUrl.trim().replace(/\/+$/, '')
        : (typeof env?.KIKI_DIVE_RELEASE_BASE_URL === 'string' && env.KIKI_DIVE_RELEASE_BASE_URL.trim()
            ? env.KIKI_DIVE_RELEASE_BASE_URL.trim().replace(/\/+$/, '')
            : DEFAULT_RELEASE_BASE_URL);
      const archiveUrl = spec.url || `${tagPrefix || `${baseUrl}/v${version}`}/${spec.archive}`;
      archivePath = path.join(stagingDir, spec.archive);
      actualSha256 = await streamUrlToFileAndSha256(archiveUrl, archivePath, { fetchFn, signal, timeoutMs });
    }

    signal?.throwIfAborted?.();
    if (actualSha256 !== expectedSha256) {
      const err = new Error(
        `kikidive archive SHA-256 mismatch (expected ${expectedSha256}, got ${actualSha256}). Nothing was installed; retry installation.`,
      );
      err.code = 'prerequisite_sha256_mismatch';
      throw err;
    }

    const extractedDir = path.join(stagingDir, 'extracted');
    if (spec.format === 'zip') {
      await extractZipToDir(archivePath, extractedDir);
    } else {
      await extractTarGzToDir(archivePath, extractedDir);
    }
    signal?.throwIfAborted?.();

    const bundleRoot = path.join(extractedDir, version, spec.target);
    const stagedBinPath = path.join(bundleRoot, spec.bin);
    const bin = await lstat(stagedBinPath);
    if (!bin.isFile() || !bin.size) throw new Error('Invalid neutral archive executable.');
    for (const reqAsset of new Set([REQUIRED_SCRCPY_ASSET_REL, ...spec.requiredAssets])) {
      if (!isSafeArchiveEntryPath(reqAsset)) throw new Error('Invalid required asset path.');
      const reqPath = path.join(bundleRoot, ...reqAsset.split('/'));
      let st;
      try {
        st = await lstat(reqPath);
      } catch {
        throw new Error(`Neutral archive is missing required asset "${reqAsset}". Nothing was installed.`);
      }
      if (!st.isFile() || st.isSymbolicLink() || st.size === 0) {
        throw new Error(`Neutral archive asset "${reqAsset}" is invalid or empty. Nothing was installed.`);
      }
    }

    if (platform !== 'win32') {
      await chmod(stagedBinPath, 0o755);
    }

    const stagedAssetsCopy = path.join(bundleRoot, 'assets');
    const stagedBinCopy = stagedBinPath;
    // Backup existing destination + sibling assets before mutating destination directory
    hadPrevBin = await pathExists(destination);
    hadPrevAssets = await pathExists(destAssetsDir);
    if (hadPrevBin || hadPrevAssets) {
      await mkdir(backupDir, { recursive: true });
      if (hadPrevAssets) {
        await rename(destAssetsDir, path.join(backupDir, 'assets'));
      }
      if (hadPrevBin) {
        await rename(destination, path.join(backupDir, 'bin'));
      }
    }

    // Atomic swap: assets first, then executable at exact `destination`
    await rename(stagedAssetsCopy, destAssetsDir);
    assetsSwapped = true;

    if (typeof _onBeforeBinarySwap === 'function') {
      await _onBeforeBinarySwap({ destination, destAssetsDir });
    }

    await rename(stagedBinCopy, destination);
    binSwapped = true;

    await rm(stagingDir, { recursive: true, force: true }).catch(() => {});
    await rm(backupDir, { recursive: true, force: true }).catch(() => {});

    return destination;
  } catch (err) {
    // Complete transactional rollback: restore previous destination + assets and leave zero residue
    if (binSwapped) {
      await rm(destination, { force: true });
    }
    if (assetsSwapped) {
      await rm(destAssetsDir, { recursive: true, force: true });
    }
    if (hadPrevBin && await pathExists(path.join(backupDir, 'bin'))) {
      await rename(path.join(backupDir, 'bin'), destination);
    }
    if (hadPrevAssets && await pathExists(path.join(backupDir, 'assets'))) {
      await rename(path.join(backupDir, 'assets'), destAssetsDir);
    }
    await rm(stagingDir, { recursive: true, force: true });
    await rm(backupDir, { recursive: true, force: true });
    throw err;
  }
}
