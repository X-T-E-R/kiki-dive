import assert from 'node:assert/strict';
import { readdir, readFile } from 'node:fs/promises';
import { createHash } from 'node:crypto';
import { join } from 'node:path';

const PACKAGE_DIRECTORIES = new Set(['dist', 'lib', 'server', 'skills', 'vendor']);
const PACKAGE_TOP_FILE = /^(kimi\.plugin\.json|entry\.mjs|adapters\.mjs|runtime\.mjs|panel\.html|settings\.html|icon\.(svg|png|webp|jpg|jpeg)|README(?:\.[a-zA-Z-]+)?\.md|LICENSE(?:\.[a-zA-Z0-9.-]+)?|NOTICE|THIRD_PARTY_NOTICES\.md)$/;

const ALLOWED_SETTINGS_PROPERTY_KEYS = new Set([
  'type',
  'title',
  'description',
  'secret',
  'default',
  'hidden',
  'group',
  'groupTitle',
  'localizations',
  'enum',
  'multiline',
  'advanced',
  'format',
  'requiredUnless',
]);

const SEMVER_RANGE_RE = /^(?:\*|(?:\^|~|>=|<=|>|<|=)?\d+(?:\.(?:\d+|x|X|\*)){0,2}(?:[-+][0-9A-Za-z.-]+)?)$/;

export async function packageFiles(root) {
  const out = [];
  async function walk(directory, prefix = '') {
    for (const entry of (await readdir(directory, { withFileTypes: true })).sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))) {
      if (entry.isSymbolicLink()) throw new Error(`Package symlink is forbidden: ${prefix}${entry.name}`);
      if (entry.name.startsWith('.') || entry.name === 'node_modules' || entry.name === '__pycache__') continue;
      const name = prefix + entry.name;
      if (entry.isDirectory()) {
        if (prefix === '' && !PACKAGE_DIRECTORIES.has(entry.name)) continue;
        await walk(join(directory, entry.name), `${name}/`);
      } else if (entry.isFile() && (prefix !== '' || PACKAGE_TOP_FILE.test(entry.name))) {
        out.push(name);
      }
    }
  }
  await walk(root);
  if (!out.includes('kimi.plugin.json') || !out.some((f) => f.startsWith('LICENSE'))) {
    throw new Error(`Package needs manifest and license: ${root}`);
  }
  return out;
}

export async function packageBytes(root, file) {
  const bytes = await readFile(join(root, file));
  const text = /\.(?:mjs|js|json|md|yaml|yml|svg|html|py)$/.test(file) || /(?:^|\/)(?:LICENSE(?:\..+)?|NOTICE)$/.test(file);
  return text ? Buffer.from(bytes.toString('utf8').replaceAll('\r\n', '\n')) : bytes;
}

export async function inputDigest(root) {
  const hash = createHash('sha256');
  for (const file of await packageFiles(root)) {
    hash.update(file).update('\0').update(await packageBytes(root, file)).update('\0');
  }
  return hash.digest('hex');
}

export async function validateRegistration(manifest, register) {
  assert.ok(manifest && typeof manifest === 'object', 'Manifest must be an object');
  assert.equal(typeof manifest.name, 'string', 'Manifest name is required');
  const extension = manifest['x-kiki'] ?? {};

  if (extension.settings !== undefined) {
    assert.equal(extension.settings.schemaVersion, 1, 'x-kiki.settings.schemaVersion must be 1');
    const schema = extension.settings.schema;
    assert.equal(schema?.type, 'object', 'x-kiki.settings.schema.type must be "object"');
    assert.ok(
      schema?.properties && typeof schema.properties === 'object' && !Array.isArray(schema.properties),
      'x-kiki.settings.schema.properties is required',
    );
    for (const [propKey, prop] of Object.entries(schema.properties)) {
      assert.ok(
        ['string', 'boolean', 'number'].includes(prop?.type),
        `x-kiki.settings.schema.properties.${propKey}.type must be string|boolean|number (got ${prop?.type})`,
      );
      for (const k of Object.keys(prop)) {
        assert.ok(ALLOWED_SETTINGS_PROPERTY_KEYS.has(k), `Unsupported x-kiki.settings property key "${k}" on ${propKey}`);
      }
    }
  }

  if (extension.dependencies !== undefined) {
    assert.ok(
      extension.dependencies && typeof extension.dependencies === 'object' && !Array.isArray(extension.dependencies),
      'x-kiki.dependencies must map plugin ids to semver ranges',
    );
    for (const [id, range] of Object.entries(extension.dependencies)) {
      assert.match(id, /^[a-z0-9][a-z0-9_-]{0,63}$/, 'Invalid dependency plugin id');
      assert.ok(typeof range === 'string' && SEMVER_RANGE_RE.test(range), `Invalid dependency range for ${id}`);
    }
  }

  const declaredTools = extension.tools === undefined ? [] : extension.tools;
  assert.ok(Array.isArray(declaredTools), 'x-kiki.tools must be an array');
  if (extension.tools !== undefined) assert.ok(extension.entry, 'tools requires x-kiki.entry');
  const declaredByName = new Map();
  for (const definition of declaredTools) {
    const id = definition?.name;
    assert.equal(typeof id, 'string', 'tools needs name');
    assert.ok(!declaredByName.has(id), `Duplicate declared tools: ${id}`);
    declaredByName.set(id, definition);
  }

  if (extension.entry === undefined) return;
  assert.equal(typeof register, 'function', `${manifest.name} entry needs register()`);

  const registered = new Set();
  const api = {
    registerTool(definition, adapter) {
      const id = definition?.name;
      assert.ok(declaredByName.has(id), `Undeclared tools: ${id}`);
      assert.ok(!registered.has(id), `Duplicate registered tools: ${id}`);
      assert.deepEqual(definition, declaredByName.get(id), `Registered tools changed: ${id}`);
      assert.equal(typeof adapter, 'function', `Tool ${definition.name} needs an execute function`);
      registered.add(id);
    },
  };

  await register(api);
  for (const id of declaredByName.keys()) {
    assert.ok(registered.has(id), `Missing registered tools: ${id}`);
  }
}
