import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  HOST_DEVICE_TOOL_OVERRIDES,
  SDK_DEVICE_FOUR_TOOLS_BASE,
  buildHostDeviceTools,
  definitions,
} from '../lib/definitions.mjs';
import { defaultScrollCenter } from '../lib/coordinates.mjs';
import {
  encodeActionStepsToRust,
  toRustCoordinateMode,
} from '../lib/device-runtime-adapter.mjs';
import { RUST_FIXTURES_DIR } from './rust-sdk.mjs';

const PLUGIN_ROOT = fileURLToPath(new URL('..', import.meta.url));

test('W4F-01: 4 device tools match locked divekit compact_device_four_tool_projection with explicit host overrides only', async () => {
  const sdkFixture = JSON.parse(
    await readFile(path.join(RUST_FIXTURES_DIR, 'compact_six_tools_schema.json'), 'utf8'),
  );
  const sdkFour = sdkFixture.slice(0, 4);

  // 1. Canonical SDK base in definitions.mjs MUST come from the generated SDK artifact
  //    (never a handwritten literal copy) and match locked divekit fixture 1:1.
  const definitionsSource = await readFile(path.join(PLUGIN_ROOT, 'lib', 'definitions.mjs'), 'utf8');
  assert.match(
    definitionsSource,
    /from\s+['"]\.\/sdk-device-tools\.generated\.mjs['"]/,
    'definitions.mjs must import SDK_DEVICE_FOUR_TOOLS_BASE from ./sdk-device-tools.generated.mjs',
  );
  assert.doesNotMatch(
    definitionsSource,
    /export\s+const\s+SDK_DEVICE_FOUR_TOOLS_BASE\s*=/,
    'definitions.mjs must not define a handwritten SDK_DEVICE_FOUR_TOOLS_BASE literal',
  );
  assert.deepEqual(
    SDK_DEVICE_FOUR_TOOLS_BASE,
    sdkFour,
    'SDK_DEVICE_FOUR_TOOLS_BASE drifted from locked divekit compact_six_tools_schema.json[0..4]',
  );

  // 2. Exposed 4 device tools MUST equal buildHostDeviceTools(sdkFour, HOST_DEVICE_TOOL_OVERRIDES).
  const expectedFour = buildHostDeviceTools(sdkFour, HOST_DEVICE_TOOL_OVERRIDES);
  assert.deepEqual(definitions.slice(0, 4), expectedFour);

  // 3. Structural schema parity: property keys, types, enums, required, additionalProperties match SDK
  //    with ONLY the explicitly declared host override (dive_observe.maxHeight omitting default: 900).
  for (let i = 0; i < 4; i += 1) {
    const sdkTool = sdkFour[i];
    const hostTool = definitions[i];
    assert.equal(hostTool.name, sdkTool.name);
    assert.equal(hostTool.schemaVersion, sdkTool.schemaVersion);
    assert.equal(hostTool.disclosure, sdkTool.disclosure);
    assert.deepEqual(hostTool.accesses, sdkTool.accesses);
    assert.equal(hostTool.parameters.additionalProperties, false);
    assert.deepEqual(hostTool.parameters.required, sdkTool.parameters.required);
    assert.deepEqual(
      Object.keys(hostTool.parameters.properties).sort(),
      Object.keys(sdkTool.parameters.properties).sort(),
      `Property key drift on ${hostTool.name}`,
    );
  }

  // 4. Product Operator tools (dive_run, dive_control) preserved and manifest budget <= 15,600 B.
  assert.deepEqual(
    definitions.map((t) => t.name),
    ['dive_targets', 'dive_observe', 'dive_act', 'dive_windows', 'dive_run', 'dive_control'],
  );
  const manifest = JSON.parse(await readFile(path.join(PLUGIN_ROOT, 'kimi.plugin.json'), 'utf8'));
  assert.deepEqual(manifest['x-kiki'].tools, definitions);
  assert.ok(Buffer.byteLength(JSON.stringify(definitions), 'utf8') <= 15_600);
});

test('W4F-02: defaultScrollCenter & encodeActionStepsToRust cover all Rust coordinate modes and reject invalid actions', () => {
  const ctx = {
    logicalSize: { width: 1920, height: 1080 },
    imageSize: { width: 1280, height: 720 },
  };
  assert.deepEqual(defaultScrollCenter('normalized1000', ctx), [500, 500]);
  assert.deepEqual(defaultScrollCenter('normalized_1000', ctx), [500, 500]);
  assert.deepEqual(defaultScrollCenter('target_normalized1000', ctx), [500, 500]);
  assert.deepEqual(defaultScrollCenter('normalized01', ctx), [0.5, 0.5]);
  assert.deepEqual(defaultScrollCenter('normalized_01', ctx), [0.5, 0.5]);
  assert.deepEqual(defaultScrollCenter('target_normalized01', ctx), [0.5, 0.5]);
  assert.deepEqual(defaultScrollCenter('image_pixels', ctx), [639.5, 359.5]);
  assert.deepEqual(defaultScrollCenter('target_pixels', ctx), [959.5, 539.5]);

  // Cropped + non-zoomRelative scroll in normalized_1000 must still center at [500, 500], NOT pixel center.
  assert.equal(
    toRustCoordinateMode('normalized_1000', { zoomRelative: false, cropped: true }),
    'target_normalized1000',
  );
  const scrolled = encodeActionStepsToRust([{ kind: 'scroll', deltaY: 240 }], {
    coordinateMode: 'normalized_1000',
    zoomRelative: false,
    cropped: true,
    ...ctx,
  });
  assert.equal(scrolled.error, undefined);
  assert.deepEqual(scrolled.steps, [{ kind: 'scroll', x: 500, y: 500, delta_x: 0, delta_y: 240 }]);

  // Misspelled/unsupported action kinds fail closed.
  const badKind = encodeActionStepsToRust([{ kind: 'tap_typo', x: 100, y: 100 }], {
    coordinateMode: 'normalized_1000',
    ...ctx,
  });
  assert.match(badKind.error || '', /not supported/i);
});
