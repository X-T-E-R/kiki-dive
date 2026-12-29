#!/usr/bin/env node
/**
 * Deterministic offline bundler for `@msgpack/msgpack@3.1.3`.
 *
 * Reads the installed pure-JS ESM sources under `node_modules/@msgpack/msgpack/dist.esm`,
 * concatenates them in dependency order while stripping only ESM import/export syntax,
 * and writes a single self-contained zero-external-dependency module to
 * `lib/vendor/msgpack-3.1.3.mjs`.
 *
 * Usage:
 *   node scripts/bundle-msgpack.mjs          # regenerate vendor bundle
 *   node scripts/bundle-msgpack.mjs --check  # verify vendor bundle matches node_modules
 */

import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const PLUGIN_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const EXPECTED_VERSION = '3.1.3';
const PACKAGE_JSON = path.join(PLUGIN_ROOT, 'node_modules', '@msgpack', 'msgpack', 'package.json');
const DIST_ESM_DIR = path.join(PLUGIN_ROOT, 'node_modules', '@msgpack', 'msgpack', 'dist.esm');
const LICENSE_FILE = path.join(PLUGIN_ROOT, 'node_modules', '@msgpack', 'msgpack', 'LICENSE');
const OUTPUT_FILE = path.join(PLUGIN_ROOT, 'lib', 'vendor', 'msgpack-3.1.3.mjs');

function fail(message) {
  console.error(`bundle-msgpack: ${message}`);
  process.exit(1);
}

if (!existsSync(PACKAGE_JSON)) {
  fail(`missing ${PACKAGE_JSON}; run "npm ci" in integrations/kiki-dive first`);
}
if (!existsSync(DIST_ESM_DIR)) {
  fail(`missing ${DIST_ESM_DIR}; run "npm ci" in integrations/kiki-dive first`);
}
if (!existsSync(LICENSE_FILE)) {
  fail(`missing ${LICENSE_FILE}; run "npm ci" in integrations/kiki-dive first`);
}

const pkg = JSON.parse(readFileSync(PACKAGE_JSON, 'utf8'));
if (pkg.version !== EXPECTED_VERSION) {
  fail(`expected @msgpack/msgpack version ${EXPECTED_VERSION}, found ${pkg.version}`);
}

const IMPORT_FROM_RE = /^\s*import\b.*\bfrom\s+["']([^"']+)["'];?\s*$/;
const EXPORT_BRACE_RE = /^\s*export\s*\{/;

function readDist(relPath) {
  const abs = path.join(DIST_ESM_DIR, relPath);
  if (!existsSync(abs)) {
    fail(`missing module ${relPath} under ${DIST_ESM_DIR}`);
  }
  return readFileSync(abs, 'utf8').replace(/\r\n/g, '\n');
}

function collectModules(entryRelPath) {
  const ordered = [];
  const visited = new Set();

  function visit(relPath) {
    const normalized = path.posix.normalize(relPath);
    if (visited.has(normalized)) return;
    visited.add(normalized);
    const raw = readDist(normalized);
    const deps = [];
    for (const line of raw.split('\n')) {
      if (!/^\s*import\b/.test(line)) continue;
      const match = line.match(IMPORT_FROM_RE);
      if (!match) {
        fail(`unsupported multi-line or non-standard import in ${normalized}: ${line.trim()}`);
      }
      const spec = match[1];
      if (spec.startsWith('.')) {
        deps.push(path.posix.join(path.posix.dirname(normalized), spec));
      } else {
        fail(`unexpected external import "${spec}" in ${normalized}`);
      }
    }
    for (const dep of deps) visit(dep);
    ordered.push({ relPath: normalized, raw });
  }

  visit(entryRelPath);
  return ordered;
}

function transformModule({ relPath, raw }) {
  const lines = raw.split('\n');
  const out = [];
  for (let line of lines) {
    if (/^\s*import\b/.test(line)) continue;
    if (/^\s*\/\/# sourceMappingURL=/.test(line)) continue;
    if (EXPORT_BRACE_RE.test(line)) continue;
    line = line
      .replace(/^export\s+const\s+/, 'const ')
      .replace(/^export\s+let\s+/, 'let ')
      .replace(/^export\s+var\s+/, 'var ')
      .replace(/^export\s+async\s+function\*?\s+/, (m) => m.replace(/^export\s+/, ''))
      .replace(/^export\s+function\*?\s+/, (m) => m.replace(/^export\s+/, ''))
      .replace(/^export\s+class\s+/, 'class ');
    if (/^\s*export\b/.test(line)) {
      fail(`unhandled export statement in ${relPath}: ${line.trim()}`);
    }
    out.push(line);
  }
  while (out.length > 0 && out[0].trim() === '') out.shift();
  while (out.length > 0 && out[out.length - 1].trim() === '') out.pop();
  return out.join('\n');
}

function collectIndexExports(rawIndex) {
  const names = [];
  for (const match of rawIndex.matchAll(/export\s*\{([^}]*)\}/g)) {
    for (const part of match[1].split(',')) {
      const name = part.trim();
      if (name && !names.includes(name)) names.push(name);
    }
  }
  return names;
}

function buildBundle() {
  const modules = collectModules('index.mjs');
  const indexEntry = modules.find((m) => m.relPath === 'index.mjs');
  const exportedNames = collectIndexExports(indexEntry.raw);
  if (exportedNames.length === 0) {
    fail('failed to discover exports from dist.esm/index.mjs');
  }

  const licenseText = readFileSync(LICENSE_FILE, 'utf8').replace(/\r\n/g, '\n').trimEnd();
  const header = [
    '// AUTO-GENERATED FILE — DO NOT EDIT MANUALLY.',
    `// Self-contained offline ESM bundle of \`@msgpack/msgpack@${EXPECTED_VERSION}\` (pure JS, zero external dependencies).`,
    '// Regenerate with: node scripts/bundle-msgpack.mjs',
    '// Verify with:     node scripts/bundle-msgpack.mjs --check',
    '//',
    `// Upstream package: @msgpack/msgpack@${EXPECTED_VERSION} (ISC License)`,
    '// --- LICENSE ---',
    ...licenseText.split('\n').map((line) => (line ? `// ${line}` : '//')),
    '// --- END LICENSE ---',
    '',
  ].join('\n');

  const body = modules
    .map(({ relPath, raw }) => {
      const transformed = transformModule({ relPath, raw });
      return `// ── @msgpack/msgpack dist.esm/${relPath} ──\n${transformed}`;
    })
    .join('\n\n');

  const footer = `\n\nexport { ${exportedNames.join(', ')} };\n`;
  const bundle = `${header}\n${body}${footer}`;

  for (const name of exportedNames) {
    const declRe = new RegExp(`\\b(?:class|function\\*?|const|let|var)\\s+${name}\\b`);
    if (!declRe.test(bundle)) {
      fail(`exported symbol "${name}" from index.mjs was not found in merged bundle`);
    }
  }

  return { bundle, moduleCount: modules.length, exportCount: exportedNames.length };
}

const checkMode = process.argv.includes('--check');
const { bundle, moduleCount, exportCount } = buildBundle();

if (checkMode) {
  if (!existsSync(OUTPUT_FILE)) {
    fail(`vendor bundle missing: ${OUTPUT_FILE}`);
  }
  const actual = readFileSync(OUTPUT_FILE, 'utf8').replace(/\r\n/g, '\n');
  if (actual !== bundle) {
    let firstDiffLine = 1;
    const aLines = actual.split('\n');
    const bLines = bundle.split('\n');
    const max = Math.max(aLines.length, bLines.length);
    for (let i = 0; i < max; i += 1) {
      if (aLines[i] !== bLines[i]) {
        firstDiffLine = i + 1;
        break;
      }
    }
    fail(
      `vendor bundle differs from node_modules/@msgpack/msgpack@${EXPECTED_VERSION} dist.esm `
      + `(file=${actual.length} chars, expected=${bundle.length} chars, first diff at line ${firstDiffLine})`,
    );
  }
  console.log(
    `OK: ${path.relative(PLUGIN_ROOT, OUTPUT_FILE)} matches @msgpack/msgpack@${EXPECTED_VERSION} `
    + `dist.esm (${moduleCount} modules, ${exportCount} exports, ${Buffer.byteLength(bundle)} bytes)`,
  );
  process.exit(0);
}

mkdirSync(path.dirname(OUTPUT_FILE), { recursive: true });
writeFileSync(OUTPUT_FILE, bundle, 'utf8');
const sha256 = createHash('sha256').update(bundle).digest('hex');
console.log(
  `Wrote ${path.relative(PLUGIN_ROOT, OUTPUT_FILE)}: ${Buffer.byteLength(bundle)} bytes, `
  + `${moduleCount} modules, ${exportCount} exports, sha256=${sha256}`,
);
