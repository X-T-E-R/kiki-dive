import assert from 'node:assert/strict';
import { mkdir, mkdtemp, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import { createCuaService } from '../lib/cua-service.mjs';
import { createSyntheticSurfacePng } from '../lib/png-utils.mjs';
import {
  buildExecuteBatchParams,
  createRustBridge,
  resolveRustBridgeBinaryPath,
} from '../lib/rust-bridge.mjs';

const tempBaseDir = path.join(os.tmpdir(), 'kiki-cua-test-stage1a');

async function makeIsolatedTmpDir(prefix) {
  await mkdir(tempBaseDir, { recursive: true });
  return mkdtemp(path.join(tempBaseDir, `${prefix}-`));
}

const PNG = createSyntheticSurfacePng(96, 54, { x: 48, y: 27, radius: 8 });

function makeShot(overrides = {}) {
  return {
    imageBase64: PNG.toString('base64'),
    mimeType: 'image/png',
    imageSize: { width: 96, height: 54 },
    logicalSize: { width: 1920, height: 1080 },
    targetOrigin: { x: 0, y: 0 },
    cropBounds: null,
    cursor: { x: 10, y: 20 },
    foregroundWindow: null,
    accessibility: [],
    ...overrides,
  };
}

function makeReceipt(steps, overrides = {}) {
  return {
    ok: true,
    sourceObservationId: 1,
    items: steps.map((_, index) => ({
      index,
      outcome: 'executed',
      receipt: { observation_id: 1, queued_ms: 0, execution_ms: 1 },
    })),
    cleanup: { attempted: false, confirmed: false },
    held: { keys: [], buttons: [] },
    executed: steps.length,
    ...overrides,
  };
}

function createStubDriver({
  captureImpl = null,
  executeBatchImpl = null,
  monitorId = 'local:monitor-0',
  monitorBounds = { width: 1920, height: 1080 },
} = {}) {
  const calls = {
    capture: [],
    executeBatch: [],
    mouseClick: [],
    mouseMove: [],
    mouseDown: [],
    mouseUp: [],
    mouseDrag: [],
    mouseScroll: [],
    keyChord: [],
    holdKey: [],
    typeText: [],
    releaseAllInputs: [],
  };
  let captureHandler = captureImpl || (() => makeShot());
  let batchHandler = executeBatchImpl || ((steps) => makeReceipt(steps));
  const driver = {
    isReady: () => true,
    getReadyInfo: () => ({
      capabilities: [
        'screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key',
        'takeover', 'windows_list', 'windows_focus', 'executeBatch',
      ],
    }),
    setCaptureImpl(fn) { captureHandler = fn; },
    setExecuteBatchImpl(fn) { batchHandler = fn; },
    calls,
    async listMonitors() {
      return {
        monitors: [{
          index: 0,
          id: monitorId,
          deviceName: 'DISPLAY1',
          primary: true,
          bounds: { x: 0, y: 0, width: monitorBounds.width, height: monitorBounds.height },
          workArea: { x: 0, y: 0, width: monitorBounds.width, height: Math.max(1, monitorBounds.height - 40) },
          dpiX: 96,
          dpiY: 96,
          scaleFactor: 1,
        }],
        virtualScreen: { x: 0, y: 0, width: monitorBounds.width, height: monitorBounds.height },
        cursor: { x: 10, y: 20 },
        selfElevated: false,
      };
    },
    async getCursorPos() {
      return { x: 10, y: 20 };
    },
    async listWindows() {
      return { windows: [] };
    },
    async status() {
      return {
        ok: true,
        coexistence: { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 },
        session: { state: 'ready', generation_id: 5, execution_epoch: 2 },
      };
    },
    async capture(args, opts) {
      calls.capture.push({ args, opts });
      return captureHandler(args, opts, calls);
    },
    async executeBatch(steps, opts) {
      calls.executeBatch.push({ steps, opts });
      return batchHandler(steps, opts, calls);
    },
    async mouseClick(args, opts) {
      calls.mouseClick.push({ args, opts });
      return { blocked: false, cursor: { x: args.screenX, y: args.screenY } };
    },
    async mouseMove(screenX, screenY, opts) {
      calls.mouseMove.push({ args: { screenX, screenY }, opts });
      return { x: screenX, y: screenY };
    },
    async mouseDown(args, opts) {
      calls.mouseDown.push({ args, opts });
      return { blocked: false };
    },
    async mouseUp(args, opts) {
      calls.mouseUp.push({ args, opts });
      return { blocked: false };
    },
    async mouseDrag(args, opts) {
      calls.mouseDrag.push({ args, opts });
      return { blocked: false };
    },
    async mouseScroll(args, opts) {
      calls.mouseScroll.push({ args, opts });
      return { blocked: false };
    },
    async keyChord(keys, opts) {
      calls.keyChord.push({ args: { keys }, opts });
      return { blocked: false };
    },
    async holdKey(key, durationMs, opts) {
      calls.holdKey.push({ args: { key, durationMs }, opts });
      return { blocked: false };
    },
    async typeText(args, opts) {
      calls.typeText.push({ args, opts });
      return { blocked: false, mode: args.mode || 'auto', length: String(args.text ?? '').length };
    },
    async releaseAllInputs(opts) {
      calls.releaseAllInputs.push({ opts });
      return { ok: true };
    },
    async stop() {
      return { ok: true, stopped: true };
    },
    async resume() {
      return { ok: true };
    },
    async dispose() {},
  };
  return driver;
}

async function createServiceForDriver(workDir, driver) {
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  return createCuaService({
    localDriver: driver,
    env: { KIKI_CUA_BUS_DIR: busDir, RUSTCUA_KIKI_BRIDGE_BIN: '' },
    dataDir: path.join(workDir, 'state'),
  });
}

function parseObservationOutput(res) {
  assert.notEqual(res.isError, true, `observe failed: ${JSON.stringify(res.output)}`);
  assert.ok(Array.isArray(res.output));
  return JSON.parse(res.output[0].text);
}

test('cua_observe stores observationId and forwards sourceObservationId for same-frame zoom with stale fallback', async () => {
  const workDir = await makeIsolatedTmpDir('observe-zoom');
  const driver = createStubDriver();
  const service = await createServiceForDriver(workDir, driver);
  try {
    const zoom = { x: 100, y: 100, width: 400, height: 300 };

    driver.setCaptureImpl((args) => makeShot({
      observationId: 7,
      derivedFromSource: args.sourceObservationId !== undefined,
      sameFrameZoomAvailable: true,
      cropBounds: args.hasCrop ? { x: 192, y: 108, width: 768, height: 324 } : null,
    }));
    const first = parseObservationOutput(await service.executeTool('cua_observe', {}));
    assert.equal(first.observationId, 7);
    assert.equal(first.derivedFromSource, false);
    assert.equal(first.sameFrameZoomAvailable, true);
    assert.equal('sourceObservationId' in driver.calls.capture[0].args, false);

    // Second observation: same-frame zoom derives from observation 7.
    const zoomed = parseObservationOutput(await service.executeTool('cua_observe', { zoom }));
    assert.equal(driver.calls.capture.length, 2);
    assert.equal(driver.calls.capture[1].args.sourceObservationId, 7);
    assert.equal(driver.calls.capture[1].args.hasCrop, true);
    assert.equal(zoomed.observationId, 7);
    assert.equal(zoomed.derivedFromSource, true);
    assert.equal(zoomed.sameFrameZoomAvailable, true);

    // Preview frames (recordObservation: false) never send sourceObservationId.
    driver.setCaptureImpl(() => makeShot({ observationId: null }));
    const preview = await service.captureTargetObservation({
      targetId: 'local:primary',
      zoom,
      recordObservation: false,
    });
    assert.equal(preview.ok, true);
    assert.equal(driver.calls.capture.length, 3);
    assert.equal('sourceObservationId' in driver.calls.capture[2].args, false);
    assert.equal(driver.calls.capture[2].args.preview, true);

    // The ledger still holds observation 7 after the non-recording preview.
    const staleError = Object.assign(new Error('observation 7 is no longer retained'), {
      code: 'stale_binding',
      rpcCode: -32005,
      data: { code: 'stale_binding', ipc_code: 'stale_binding', message: 'observation 7 is no longer retained' },
    });
    let staleAttempts = 0;
    driver.setCaptureImpl((args) => {
      if (args.sourceObservationId !== undefined) {
        staleAttempts += 1;
        throw staleError;
      }
      return makeShot({
        observationId: 8,
        derivedFromSource: false,
        sameFrameZoomAvailable: true,
        cropBounds: args.hasCrop ? { x: 192, y: 108, width: 768, height: 324 } : null,
      });
    });
    const recovered = parseObservationOutput(await service.executeTool('cua_observe', { zoom }));
    assert.equal(staleAttempts, 1);
    assert.equal(driver.calls.capture.length, 5);
    assert.equal(driver.calls.capture[3].args.sourceObservationId, 7);
    assert.equal('sourceObservationId' in driver.calls.capture[4].args, false);
    assert.equal(recovered.observationId, 8);
    assert.equal(recovered.derivedFromSource, false);

    // The fallback refreshed the ledger, so the next zoom targets observation 8.
    driver.setCaptureImpl((args) => makeShot({
      observationId: 8,
      derivedFromSource: true,
      sameFrameZoomAvailable: true,
      cropBounds: { x: 192, y: 108, width: 768, height: 324 },
    }));
    const derivedAgain = parseObservationOutput(await service.executeTool('cua_observe', { zoom }));
    assert.equal(driver.calls.capture.length, 6);
    assert.equal(driver.calls.capture[5].args.sourceObservationId, 8);
    assert.equal(derivedAgain.observationId, 8);
    assert.equal(derivedAgain.derivedFromSource, true);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('cua_act aggregates contiguous deterministic local actions into one executeBatch call with raw coordinates and keeps JS-unique steps serial', async () => {
  const workDir = await makeIsolatedTmpDir('act-batch');
  const driver = createStubDriver();
  const fullGeometry = {
    source_bounds: { x: 0, y: 0, width: 1920, height: 1080 },
    roi: { x: 0, y: 0, width: 1920, height: 1080 },
    image_width: 1920,
    image_height: 1080,
  };
  driver.setCaptureImpl(() => makeShot({
    observationId: 7,
    geometry: fullGeometry,
    sameFrameZoomAvailable: true,
  }));
  const service = await createServiceForDriver(workDir, driver);
  try {
    const observed = parseObservationOutput(await service.executeTool('cua_observe', {}));
    assert.equal(observed.observationId, 7);
    const res = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [
        { kind: 'click', x: 100, y: 100 },
        { kind: 'move', x: 200, y: 100 },
        { kind: 'type', text: 'hi', submit: true },
        { kind: 'click', x: 300, y: 300, modifiers: ['Control'] },
        { kind: 'hold_key', key: 'Shift', durationMs: 10 },
        { kind: 'scroll', x: 400, y: 400, deltaY: -1 },
        { kind: 'wait', durationMs: 50 },
      ],
    });
    assert.notEqual(res.isError, true, `act failed: ${res.output}`);
    const parsed = JSON.parse(res.output);
    assert.equal(parsed.ok, true);
    assert.equal(parsed.executed, 7);
    assert.equal(parsed.results.length, 7);
    assert.deepEqual(parsed.results.map((item) => item.kind), [
      'click', 'move', 'type', 'click', 'hold_key', 'scroll', 'wait',
    ]);
    assert.deepEqual(parsed.results[0].point, { x: 100, y: 100, coordinateMode: 'normalized_1000' });
    assert.deepEqual(parsed.results[1].point, { x: 200, y: 100, coordinateMode: 'normalized_1000' });
    assert.deepEqual(parsed.results[2], { kind: 'type', mode: 'auto', length: 2 });
    assert.equal(parsed.results[3].kind, 'click');
    assert.deepEqual(parsed.results[5].point, { x: 400, y: 400, coordinateMode: 'normalized_1000' });

    assert.equal(driver.calls.executeBatch.length, 2);
    // Batchable actions forward raw dialect coordinates; JS never pre-clamps
    // them into screenX/screenY.
    assert.deepEqual(driver.calls.executeBatch[0].steps, [
      { kind: 'click', x: 100, y: 100, button: 'left', count: 1 },
      { kind: 'move', x: 200, y: 100 },
      { kind: 'type', text: 'hi', mode: 'auto' },
      { kind: 'key', keys: ['Enter'] },
    ]);
    assert.equal(driver.calls.executeBatch[0].opts.sourceObservationId, 7);
    assert.equal(driver.calls.executeBatch[0].opts.coordinateMode, 'normalized_1000');
    assert.equal(driver.calls.executeBatch[0].opts.zoomRelative, false);
    assert.deepEqual(driver.calls.executeBatch[0].opts.viewGeometry, fullGeometry);
    assert.equal(driver.calls.executeBatch[0].opts.expectedGenerationId, 5);
    assert.equal(driver.calls.executeBatch[0].opts.expectedExecutionEpoch, 2);
    assert.deepEqual(driver.calls.executeBatch[1].steps, [
      { kind: 'scroll', x: 400, y: 400, deltaX: 0, deltaY: -1 },
      { kind: 'wait', durationMs: 50 },
    ]);

    // JS-unique steps ran through their dedicated per-action RPCs.
    assert.equal(driver.calls.mouseClick.length, 1);
    assert.deepEqual(driver.calls.mouseClick[0].args, {
      screenX: 576,
      screenY: 324,
      button: 'left',
      count: 1,
      modifiers: ['Control'],
    });
    assert.equal(driver.calls.holdKey.length, 1);
    assert.deepEqual(driver.calls.holdKey[0].args, { key: 'Shift', durationMs: 10 });
    assert.equal(driver.calls.mouseMove.length, 0);
    assert.equal(driver.calls.typeText.length, 0);
    assert.equal(driver.calls.mouseScroll.length, 0);

    // A single deterministic action on a batch-capable driver also uses one batch RPC.
    const single = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [{ kind: 'click', x: 500, y: 500 }],
    });
    assert.notEqual(single.isError, true, `single act failed: ${single.output}`);
    assert.equal(JSON.parse(single.output).executed, 1);
    assert.equal(driver.calls.executeBatch.length, 3);
    assert.deepEqual(driver.calls.executeBatch[2].steps, [
      { kind: 'click', x: 500, y: 500, button: 'left', count: 1 },
    ]);
    assert.equal(driver.calls.mouseClick.length, 1);

    // observeAfter still captures a settled post-action observation after a batch.
    const capturesBefore = driver.calls.capture.length;
    const observedAct = await service.executeTool('cua_act', {
      settleMs: 0,
      actions: [{ kind: 'move', x: 250, y: 250 }],
    });
    assert.notEqual(observedAct.isError, true, `observed act failed: ${JSON.stringify(observedAct.output)}`);
    assert.equal(driver.calls.capture.length, capturesBefore + 1);
    assert.equal(driver.calls.executeBatch.length, 4);
    assert.deepEqual(driver.calls.executeBatch[3].steps, [
      { kind: 'move', x: 250, y: 250 },
    ]);
    const observedJson = parseObservationOutput(observedAct);
    assert.equal(observedJson.actionResult.executed, 1);
    assert.equal(observedJson.actionResult.results[0].kind, 'move');
    assert.equal(driver.calls.capture[capturesBefore].args.preview, false);

    // Clipboard typing stays on its JS-owned RPC and splits the batch run.
    const mixed = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [
        { kind: 'move', x: 100, y: 100 },
        { kind: 'type', text: 'paste', mode: 'clipboard' },
        { kind: 'click', x: 200, y: 200 },
      ],
    });
    assert.notEqual(mixed.isError, true, `mixed act failed: ${mixed.output}`);
    const mixedJson = JSON.parse(mixed.output);
    assert.equal(mixedJson.executed, 3);
    assert.deepEqual(mixedJson.results.map((item) => item.kind), ['move', 'type', 'click']);
    assert.equal(driver.calls.typeText.length, 1);
    assert.equal(driver.calls.typeText[0].args.mode, 'clipboard');
    assert.equal(driver.calls.executeBatch.length, 6);
    assert.deepEqual(driver.calls.executeBatch[4].steps, [
      { kind: 'move', x: 100, y: 100 },
    ]);
    assert.deepEqual(driver.calls.executeBatch[5].steps, [
      { kind: 'click', x: 200, y: 200, button: 'left', count: 1 },
    ]);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('cua_observe forwards monitorId and cua_act image_pixels passes raw coordinates without clamping', async () => {
  const workDir = await makeIsolatedTmpDir('image-pixels');
  const driver = createStubDriver({
    monitorId: '4k-primary',
    monitorBounds: { width: 1280, height: 720 },
  });
  const fullGeometry = {
    source_bounds: { x: 0, y: 0, width: 1280, height: 720 },
    roi: { x: 0, y: 0, width: 1280, height: 720 },
    image_width: 1280,
    image_height: 720,
  };
  const zoomedGeometry = {
    source_bounds: { x: 0, y: 0, width: 1280, height: 720 },
    roi: { x: 100, y: 50, width: 640, height: 360 },
    image_width: 640,
    image_height: 360,
  };
  driver.setCaptureImpl(() => makeShot({
    observationId: 7,
    imageSize: { width: 1280, height: 720 },
    logicalSize: { width: 1280, height: 720 },
    geometry: fullGeometry,
    sameFrameZoomAvailable: true,
  }));
  const service = await createServiceForDriver(workDir, driver);
  try {
    const observed = parseObservationOutput(await service.executeTool('cua_observe', {}));
    assert.equal(observed.observationId, 7);
    assert.equal(driver.calls.capture.length, 1);
    assert.equal(driver.calls.capture[0].args.monitorId, '4k-primary');
    assert.equal(driver.calls.capture[0].args.preview, false);
    assert.equal(driver.calls.capture[0].args.targetW, 1280);
    assert.equal(driver.calls.capture[0].args.targetH, 720);

    // (1280, 719) is outside a 1280x720 image: JS must forward it unchanged
    // and let the bridge reject it, never clamp it to (1279, 719).
    driver.setExecuteBatchImpl(() => {
      const err = new Error('image pixel (1280, 719) outside active content rect');
      err.code = 'invalid_params';
      err.rpcCode = -32602;
      throw err;
    });
    const rejected = await service.executeTool('cua_act', {
      observeAfter: false,
      coordinateMode: 'image_pixels',
      actions: [{ kind: 'click', x: 1280, y: 719 }],
    });
    assert.equal(rejected.isError, true);
    const rejectedJson = JSON.parse(rejected.output);
    assert.equal(rejectedJson.code, 'invalid_params');
    assert.match(rejectedJson.message, /outside active content rect/);
    assert.equal(rejectedJson.executed, 0);
    assert.deepEqual(rejectedJson.results, []);
    assert.equal(driver.calls.executeBatch.length, 1);
    assert.deepEqual(driver.calls.executeBatch[0].steps, [
      { kind: 'click', x: 1280, y: 719, button: 'left', count: 1 },
    ]);
    assert.equal(driver.calls.executeBatch[0].opts.sourceObservationId, 7);
    assert.equal(driver.calls.executeBatch[0].opts.coordinateMode, 'image_pixels');
    assert.equal(driver.calls.executeBatch[0].opts.zoomRelative, false);
    assert.deepEqual(driver.calls.executeBatch[0].opts.viewGeometry, fullGeometry);
    assert.equal(driver.calls.mouseClick.length, 0, 'must not silently fall back to clamped serial clicks');

    // The inclusive endpoint (1279, 719) succeeds with the same raw wire shape.
    driver.setExecuteBatchImpl((steps) => makeReceipt(steps));
    const accepted = await service.executeTool('cua_act', {
      observeAfter: false,
      coordinateMode: 'image_pixels',
      actions: [{ kind: 'click', x: 1279, y: 719 }],
    });
    assert.notEqual(accepted.isError, true, `accepted act failed: ${accepted.output}`);
    const acceptedJson = JSON.parse(accepted.output);
    assert.equal(acceptedJson.executed, 1);
    assert.deepEqual(acceptedJson.results, [
      { kind: 'click', point: { x: 1279, y: 719, coordinateMode: 'image_pixels' } },
    ]);
    assert.deepEqual(driver.calls.executeBatch[1].steps, [
      { kind: 'click', x: 1279, y: 719, button: 'left', count: 1 },
    ]);

    // A zoomed observe stores its ViewGeometry and reuses the source observation id.
    driver.setCaptureImpl((args) => makeShot({
      observationId: 7,
      derivedFromSource: args.sourceObservationId !== undefined,
      cropBounds: args.hasCrop ? { x: 100, y: 50, width: 640, height: 360 } : null,
      imageSize: { width: 640, height: 360 },
      logicalSize: { width: 1280, height: 720 },
      geometry: zoomedGeometry,
      sameFrameZoomAvailable: true,
    }));
    const zoomed = parseObservationOutput(await service.executeTool('cua_observe', {
      coordinateMode: 'target_pixels',
      zoom: { x: 100, y: 50, width: 640, height: 360 },
    }));
    assert.equal(zoomed.observationId, 7);
    assert.equal(zoomed.derivedFromSource, true);
    assert.equal(driver.calls.capture.length, 2);
    assert.equal(driver.calls.capture[1].args.monitorId, '4k-primary');
    assert.equal(driver.calls.capture[1].args.sourceObservationId, 7);
    assert.equal(driver.calls.capture[1].args.hasCrop, true);
    assert.equal(driver.calls.capture[1].args.cropX, 100);
    assert.equal(driver.calls.capture[1].args.cropY, 50);

    driver.setExecuteBatchImpl((steps) => makeReceipt(steps));
    const zoomAct = await service.executeTool('cua_act', {
      observeAfter: false,
      coordinateMode: 'target_pixels',
      zoomRelative: true,
      actions: [{ kind: 'move', x: 300, y: 170 }],
    });
    assert.notEqual(zoomAct.isError, true, `zoom act failed: ${zoomAct.output}`);
    assert.equal(JSON.parse(zoomAct.output).executed, 1);
    const zoomBatch = driver.calls.executeBatch.at(-1);
    assert.deepEqual(zoomBatch.steps, [{ kind: 'move', x: 300, y: 170 }]);
    assert.equal(zoomBatch.opts.sourceObservationId, 7);
    assert.equal(zoomBatch.opts.coordinateMode, 'target_pixels');
    assert.equal(zoomBatch.opts.zoomRelative, true);
    assert.deepEqual(zoomBatch.opts.viewGeometry, zoomedGeometry);
    assert.equal(driver.calls.mouseMove.length, 0);
    assert.equal(driver.calls.mouseClick.length, 0);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('cua_act without a prior observation sends null sourceObservationId and surfaces the bridge rejection', async () => {
  const workDir = await makeIsolatedTmpDir('no-observation');
  const driver = createStubDriver();
  driver.setExecuteBatchImpl(() => {
    const err = new Error('executeBatch requires sourceObservationId from a prior capture');
    err.code = 'invalid_params';
    err.rpcCode = -32602;
    throw err;
  });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const res = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [{ kind: 'move', x: 100, y: 100 }],
    });
    assert.equal(res.isError, true);
    const parsed = JSON.parse(res.output);
    assert.equal(parsed.code, 'invalid_params');
    assert.match(parsed.message, /sourceObservationId/);
    assert.equal(parsed.executed, 0);
    assert.equal(driver.calls.executeBatch.length, 1);
    assert.equal(driver.calls.executeBatch[0].opts.sourceObservationId, null);
    assert.equal(driver.calls.executeBatch[0].opts.viewGeometry, null);
    assert.equal(driver.calls.capture.length, 0, 'never auto-captures to manufacture a source observation');
    assert.equal(driver.calls.mouseMove.length, 0);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('cua_act surfaces a stale source observation rejection without retry or re-capture', async () => {
  const workDir = await makeIsolatedTmpDir('stale-source');
  const driver = createStubDriver();
  const geometryF7 = {
    source_bounds: { x: 0, y: 0, width: 1920, height: 1080 },
    roi: { x: 0, y: 0, width: 1920, height: 1080 },
    image_width: 1920,
    image_height: 1080,
  };
  driver.setCaptureImpl(() => makeShot({
    observationId: 7,
    geometry: geometryF7,
    sameFrameZoomAvailable: true,
  }));
  const service = await createServiceForDriver(workDir, driver);
  try {
    const observed = parseObservationOutput(await service.executeTool('cua_observe', {}));
    assert.equal(observed.observationId, 7);
    assert.equal(driver.calls.capture.length, 1);

    // A newer observation 8 now exists on the daemon (captured elsewhere), so
    // binding this batch to F7 is rejected as a stale action nack.
    driver.setExecuteBatchImpl(() => {
      const err = new Error('Stale observation (generation 5, revision 3)');
      err.code = 'action_nack';
      err.rpcCode = -32006;
      err.data = { code: 'action_nack', reason: 'Stale observation', outcome: { status: 'nack', reason: 'Stale observation' } };
      throw err;
    });
    const res = await service.executeTool('cua_act', {
      observeAfter: false,
      coordinateMode: 'target_pixels',
      actions: [{ kind: 'click', x: 100, y: 50 }],
    });
    assert.equal(res.isError, true);
    const parsed = JSON.parse(res.output);
    assert.equal(parsed.ok, false);
    assert.equal(parsed.code, 'action_nack');
    assert.match(parsed.message, /Stale observation/);
    assert.equal(parsed.executed, 0);
    assert.deepEqual(parsed.results, []);
    assert.equal(driver.calls.executeBatch.length, 1, 'stale rejection must not retry the batch');
    assert.equal(driver.calls.executeBatch[0].opts.sourceObservationId, 7);
    assert.deepEqual(driver.calls.executeBatch[0].opts.viewGeometry, geometryF7);
    assert.equal(driver.calls.capture.length, 1, 'stale rejection must not trigger re-observation');
    assert.equal(driver.calls.mouseClick.length, 0);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('buildExecuteBatchParams forwards raw steps, source binding, coordinate mode, zoomRelative, and viewGeometry without auth leakage', () => {
  const steps = [{ kind: 'move', x: 1280, y: 719 }];
  const viewGeometry = {
    source_bounds: { x: 0, y: 0, width: 1280, height: 720 },
    roi: { x: 0, y: 0, width: 1280, height: 720 },
    image_width: 1280,
    image_height: 720,
  };
  const params = buildExecuteBatchParams(steps, {
    sourceObservationId: 7,
    coordinateMode: 'image_pixels',
    zoomRelative: true,
    viewGeometry,
    humanPanelToken: 'must-not-leak',
    expectedGenerationId: 5,
    expectedExecutionEpoch: 2,
    timeoutMs: 5000,
    signal: new AbortController().signal,
  });
  assert.deepEqual(params, {
    steps,
    sourceObservationId: 7,
    coordinateMode: 'image_pixels',
    zoomRelative: true,
    viewGeometry,
  });
  assert.equal(params.steps[0].x, 1280);
  assert.equal('screenX' in params.steps[0], false);
  assert.equal('humanPanelToken' in params, false);

  assert.deepEqual(buildExecuteBatchParams('not-an-array'), { steps: [] });
  assert.deepEqual(
    buildExecuteBatchParams(steps, {
      sourceObservationId: null,
      coordinateMode: 'target_pixels',
      zoomRelative: false,
      viewGeometry: null,
    }),
    { steps, coordinateMode: 'target_pixels', zoomRelative: false },
  );
});

test('real cua-kiki-bridge binary advertises live executeBatch capabilities and enforces source observation binding', async () => {
  const binaryPath = resolveRustBridgeBinaryPath();
  assert.ok(
    binaryPath,
    'cua-kiki-bridge binary not found; run `cargo build -p cua-kiki-bridge --no-default-features` before JS tests',
  );
  const bridge = createRustBridge({
    binaryPath,
    embedded: true,
    env: {},
    idleTimeoutMs: 0,
    bootTimeoutMs: 20_000,
  });
  try {
    await bridge.warmup();
    const ready = bridge.getReadyInfo();
    assert.ok(ready, 'ready line must be captured from the real binary');
    assert.equal(ready.backend, 'cua-kiki-bridge');
    assert.ok(Array.isArray(ready.capabilities));
    assert.ok(ready.capabilities.includes('executeBatch'));
    assert.ok(ready.capabilities.includes('windows_list'));
    for (const unsupported of ['som', 'clipboard', 'window_capture', 'windows_restore']) {
      assert.equal(ready.capabilities.includes(unsupported), false);
    }

    const status = await bridge.status();
    assert.equal(status.mode, 'embedded');
    assert.ok(Array.isArray(status.capabilities));
    assert.deepEqual(status.capabilities, ready.capabilities);

    // Missing sourceObservationId is rejected before any desktop input.
    await assert.rejects(
      bridge.executeBatch([{ kind: 'move', x: 10, y: 10 }], { coordinateMode: 'target_pixels' }),
      (err) => {
        assert.equal(err.code, 'invalid_params');
        assert.equal(err.rpcCode, -32602);
        assert.match(err.message, /sourceObservationId/);
        return true;
      },
    );

    // Unknown source observation binding is rejected as stale_binding before
    // any desktop capture or input.
    await assert.rejects(
      bridge.executeBatch([{ kind: 'move', x: 10, y: 10 }], {
        sourceObservationId: 1,
        coordinateMode: 'target_pixels',
      }),
      (err) => {
        assert.equal(err.code, 'stale_binding');
        assert.equal(err.rpcCode, -32005);
        return true;
      },
    );

    // The real binary consumes viewGeometry and rejects out-of-domain raw
    // image_pixels through the contract mapper before touching the desktop.
    const viewGeometry = {
      source_bounds: { x: 0, y: 0, width: 1280, height: 720 },
      roi: { x: 0, y: 0, width: 1280, height: 720 },
      image_width: 1280,
      image_height: 720,
    };
    await assert.rejects(
      bridge.executeBatch([{ kind: 'click', x: 1280, y: 719 }], {
        sourceObservationId: 1,
        coordinateMode: 'image_pixels',
        viewGeometry,
      }),
      (err) => {
        assert.equal(err.code, 'invalid_params');
        assert.equal(err.rpcCode, -32602);
        return true;
      },
    );

    // A valid raw endpoint with an unbound observation reaches the core and is
    // rejected as a stale action nack with zero desktop input.
    await assert.rejects(
      bridge.executeBatch([{ kind: 'click', x: 1279, y: 719 }], {
        sourceObservationId: 1,
        coordinateMode: 'image_pixels',
        viewGeometry,
      }),
      (err) => {
        assert.equal(err.code, 'action_nack');
        assert.equal(err.rpcCode, -32006);
        return true;
      },
    );
  } finally {
    await bridge.dispose();
  }
});

test('cua_act maps executeBatch receipt failures, throws, and unconfirmed cleanup honestly', async () => {
  const workDir = await makeIsolatedTmpDir('act-batch-fail');
  const driver = createStubDriver();
  const service = await createServiceForDriver(workDir, driver);
  try {
    // Item 1 fails and item 2 was skipped after the fail-fast tail.
    driver.setExecuteBatchImpl((steps) => makeReceipt(steps, {
      items: [
        { index: 0, outcome: 'executed', receipt: { observation_id: 1, queued_ms: 0, execution_ms: 1 } },
        { index: 1, outcome: 'failed', code: 'backend_error', detail: 'injected batch failure' },
        { index: 2, outcome: 'skipped', code: 'batch_aborted', detail: 'Skipped after step 1 (backend_error)' },
      ],
      cleanup: { attempted: true, confirmed: true },
      executed: 1,
    }));
    const failed = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [
        { kind: 'click', x: 100, y: 100 },
        { kind: 'move', x: 200, y: 100 },
        { kind: 'type', text: 'never' },
      ],
    });
    assert.equal(failed.isError, true);
    const failedJson = JSON.parse(failed.output);
    assert.equal(failedJson.ok, false);
    assert.equal(failedJson.code, 'backend_error');
    assert.equal(failedJson.message, 'injected batch failure');
    assert.equal(failedJson.executed, 1);
    assert.equal(failedJson.failedStepIndex, 1);
    assert.equal(failedJson.failedAction, 'move');
    assert.equal(failedJson.results.length, 1);
    assert.equal(failedJson.results[0].kind, 'click');
    assert.equal('cleanupError' in failedJson, false);

    // Front-loaded validation failure (Skipped before Failed) reports the actual failed step.
    driver.setExecuteBatchImpl((steps) => makeReceipt(steps, {
      items: [
        { index: 0, outcome: 'skipped', code: 'batch_validation_failed', detail: 'Skipped due to invalid step 1' },
        { index: 1, outcome: 'failed', code: 'invalid_step', detail: 'Key chord must contain non-empty key names' },
        { index: 2, outcome: 'skipped', code: 'batch_validation_failed', detail: 'Skipped due to invalid step 1' },
      ],
      cleanup: { attempted: false, confirmed: false },
      executed: 0,
    }));
    const invalidBatch = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [
        { kind: 'click', x: 100, y: 100 },
        { kind: 'key', keys: [] },
        { kind: 'move', x: 200, y: 100 },
      ],
    });
    assert.equal(invalidBatch.isError, true);
    const invalidBatchJson = JSON.parse(invalidBatch.output);
    assert.equal(invalidBatchJson.code, 'invalid_step');
    assert.equal(invalidBatchJson.message, 'Key chord must contain non-empty key names');
    assert.equal(invalidBatchJson.executed, 0);
    assert.equal(invalidBatchJson.failedStepIndex, 0);
    assert.equal(invalidBatchJson.failedAction, 'key');
    assert.deepEqual(invalidBatchJson.results, []);

    // Interrupted item with unconfirmed cleanup surfaces both the outcome and the cleanup error.
    driver.setExecuteBatchImpl((steps) => makeReceipt(steps, {
      items: [
        { index: 0, outcome: 'executed', receipt: { observation_id: 1, queued_ms: 0, execution_ms: 1 } },
        { index: 1, outcome: 'interrupted', code: 'cancelled', detail: 'Desktop operation cancelled' },
      ],
      cleanup: { attempted: true, confirmed: false, error: 'release failed by driver' },
      executed: 1,
    }));
    const interrupted = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [{ kind: 'click', x: 100, y: 100 }, { kind: 'move', x: 200, y: 100 }],
    });
    assert.equal(interrupted.isError, true);
    const interruptedJson = JSON.parse(interrupted.output);
    assert.equal(interruptedJson.code, 'cancelled');
    assert.equal(interruptedJson.executed, 1);
    assert.equal(interruptedJson.failedAction, 'move');
    assert.equal(interruptedJson.outcome.status, 'interrupted');
    assert.equal(interruptedJson.outcome.code, 'cancelled');
    assert.equal(interruptedJson.cleanupError, 'release failed by driver');

    // Once cleanup is unconfirmed, later local actions are blocked until explicit recovery.
    const callsBeforeBlocked = driver.calls.executeBatch.length;
    const blocked = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [{ kind: 'click', x: 100, y: 100 }],
    });
    assert.equal(blocked.isError, true);
    assert.equal(JSON.parse(blocked.output).code, 'takeover_cleanup_unconfirmed');
    assert.equal(driver.calls.executeBatch.length, callsBeforeBlocked, 'blocked act must not reach executeBatch');
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('cua_act maps executeBatch RPC-level throws without pretending any step executed', async () => {
  const workDir = await makeIsolatedTmpDir('act-batch-throw');
  const driver = createStubDriver();
  const service = await createServiceForDriver(workDir, driver);
  try {
    driver.setExecuteBatchImpl(() => {
      const err = new Error('batch step validation failed');
      err.code = 'invalid_params';
      throw err;
    });
    const res = await service.executeTool('cua_act', {
      observeAfter: false,
      actions: [{ kind: 'click', x: 100, y: 100 }, { kind: 'move', x: 200, y: 100 }],
    });
    assert.equal(res.isError, true);
    const parsed = JSON.parse(res.output);
    assert.equal(parsed.ok, false);
    assert.equal(parsed.code, 'invalid_params');
    assert.equal(parsed.message, 'batch step validation failed');
    assert.equal(parsed.executed, 0);
    assert.equal(parsed.failedStepIndex, 0);
    assert.equal(parsed.failedAction, 'click');
    assert.deepEqual(parsed.results, []);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});
