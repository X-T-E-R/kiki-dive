import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { packageFiles } from './host-harness.mjs';
import { computeScaledDimensions } from '../lib/coordinates.mjs';
import { createCuaService } from '../lib/cua-service.mjs';
import { CUA_SETTINGS_SCHEMA, definitions, normalizeCuaSettings } from '../lib/definitions.mjs';
import {
  createSyntheticSurfacePng,
  cropAndScaleRgba,
  decodePngToRgba,
  encodeRgbaPng,
} from '../lib/png-utils.mjs';
import { createCuaProviderServer } from '../lib/provider-bus.mjs';
import {
  createRustBridge,
  resolveConfiguredRustBridgeBinary,
  resolveRustBridgeBinaryPath,
} from '../lib/rust-bridge.mjs';

const pluginRoot = fileURLToPath(new URL('../', import.meta.url));
const tempBaseDir = path.join(os.tmpdir(), 'kiki-cua-test');

async function makeIsolatedTmpDir(prefix) {
  await mkdir(tempBaseDir, { recursive: true });
  return mkdtemp(path.join(tempBaseDir, `${prefix}-`));
}

function createTestDriver({ withStop = true, withAuthority = false } = {}) {
  let cursor = { x: 200, y: 200 };
  let releasedCount = 0;
  let stopCalls = 0;
  let resumeCalls = 0;
  let clickCalls = 0;
  let acquireBehavior = 'allow';
  let leaseCounter = 0;
  const leaseCalls = { acquire: [], release: [] };
  const fullPng = createSyntheticSurfacePng(1920, 1080, { x: 960, y: 540, radius: 18 });
  const decodedFull = decodePngToRgba(fullPng);

  const driver = {
    get state() {
      return {
        cursor,
        releasedCount,
        stopCalls,
        resumeCalls,
        clickCalls,
      };
    },
    leaseCalls,
    setPhysicalCursor(x, y) {
      cursor = { x, y };
    },
    setAcquireBehavior(value) {
      acquireBehavior = value;
    },
    async listMonitors() {
      return {
        monitors: [{
          index: 0,
          id: 'local:monitor-0',
          deviceName: 'DISPLAY1',
          primary: true,
          bounds: { x: 0, y: 0, width: 1920, height: 1080 },
          workArea: { x: 0, y: 0, width: 1920, height: 1040 },
          dpiX: 96,
          dpiY: 96,
          scaleFactor: 1,
        }],
        virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
        cursor,
        selfElevated: false,
      };
    },
    async getCursorPos() {
      return { ...cursor };
    },
    async listWindows() {
      return { windows: [] };
    },
    async focusWindow(hwnd) {
      return { hwnd, windowId: hwnd, title: 'Window', bounds: { x: 0, y: 0, width: 800, height: 600 }, scaleFactor: 1, dpi: 96 };
    },
    async restoreWindow(hwnd) {
      return { hwnd, windowId: hwnd, title: 'Window', bounds: { x: 0, y: 0, width: 800, height: 600 }, scaleFactor: 1, dpi: 96 };
    },
    async capture({ originX, originY, targetW, targetH, hasCrop, cropX, cropY, cropW, cropH, maxWidth, maxHeight }) {
      const viewW = hasCrop ? cropW : targetW;
      const viewH = hasCrop ? cropH : targetH;
      const scaled = computeScaledDimensions(viewW, viewH, maxWidth || 1280, maxHeight || 900);
      const cropRect = hasCrop ? { x: cropX, y: cropY, width: cropW, height: cropH } : null;
      const rgba = cropAndScaleRgba(decodedFull.rgba, decodedFull.width, decodedFull.height, cropRect, scaled.width, scaled.height);
      const png = encodeRgbaPng(scaled.width, scaled.height, rgba);
      return {
        imageBase64: png.toString('base64'),
        byteLength: png.length,
        imageSize: { width: scaled.width, height: scaled.height },
        logicalSize: { width: targetW, height: targetH },
        targetOrigin: { x: originX, y: originY },
        cropBounds: cropRect,
        cursor: { ...cursor },
        foregroundWindow: { hwnd: '0x100', title: 'Sample', processName: 'sample' },
        accessibility: [],
      };
    },
    async mouseClick({ screenX, screenY }) {
      clickCalls += 1;
      cursor = { x: screenX, y: screenY };
      return { blocked: false, cursor: { ...cursor } };
    },
    async mouseMove(screenX, screenY) {
      cursor = { x: screenX, y: screenY };
      return { ...cursor };
    },
    async mouseDown({ hasCoords, screenX, screenY }) {
      if (hasCoords) cursor = { x: screenX, y: screenY };
      return { blocked: false, cursor: { ...cursor } };
    },
    async mouseUp({ hasCoords, screenX, screenY }) {
      if (hasCoords) cursor = { x: screenX, y: screenY };
      return { blocked: false, cursor: { ...cursor } };
    },
    async mouseDrag({ endX, endY }) {
      cursor = { x: endX, y: endY };
      return { blocked: false, cursor: { ...cursor } };
    },
    async mouseScroll({ screenX, screenY }) {
      cursor = { x: screenX, y: screenY };
      return { blocked: false, cursor: { ...cursor } };
    },
    async keyChord() {
      return { blocked: false };
    },
    async holdKey() {
      return { blocked: false };
    },
    async typeText({ text }) {
      return { blocked: false, mode: 'unicode', length: text.length };
    },
    async clipboardGet() {
      return { text: '' };
    },
    async clipboardSet() {
      return { ok: true };
    },
    async releaseAllInputs() {
      releasedCount += 1;
      return { ok: true };
    },
    async dispose() {},
  };

  if (withStop) {
    driver.stop = async () => {
      stopCalls += 1;
      return { ok: true, stopped: true };
    };
    driver.resume = async () => {
      resumeCalls += 1;
      return { ok: true };
    };
  }

  if (withAuthority) {
    driver.acquireRemoteLease = async (request) => {
      leaseCalls.acquire.push(request);
      if (acquireBehavior === 'throw') {
        const err = new Error('Lease service unavailable');
        err.code = 'authority_unavailable';
        throw err;
      }
      if (acquireBehavior === 'deny') {
        return {
          ok: false,
          code: 'authority_lease_denied',
          message: 'No execution authority lease available.',
          leaseId: null,
        };
      }
      leaseCounter += 1;
      return {
        ok: true,
        lease: {
          lease_id: leaseCounter,
          holder: { owner: 'mcp', client: 'kiki-cua' },
          ttl_ms: 30_000,
        },
      };
    };
    driver.releaseRemoteLease = async (payload) => {
      leaseCalls.release.push(payload);
      return { ok: true };
    };
  }
  return driver;
}

function createLoggedFactoryDriver(label, events, { failWarmup = false } = {}) {
  const driver = createTestDriver({ withStop: true });
  const originalStop = driver.stop;
  const originalRelease = driver.releaseAllInputs;
  const originalDispose = driver.dispose;
  driver.stop = async (...args) => {
    events.push(`${label}:stop`);
    return originalStop(...args);
  };
  driver.releaseAllInputs = async (...args) => {
    events.push(`${label}:releaseAllInputs`);
    return originalRelease(...args);
  };
  driver.dispose = async (...args) => {
    events.push(`${label}:dispose`);
    return originalDispose(...args);
  };
  driver.warmup = async () => {
    events.push(`${label}:warmup`);
    if (failWarmup) throw new Error(`${label} warmup failed`);
    return { ok: true };
  };
  return driver;
}

async function createMockBridgeFixture() {
  const workDir = await makeIsolatedTmpDir('rust-bridge');
  const scriptPath = path.join(workDir, 'mock-bridge.mjs');
  const logPath = path.join(workDir, 'bridge-log.jsonl');
  const fakeBinaryPath = path.join(workDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBinaryPath, '', 'utf8');

  const script = `import { appendFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

const logPath = ${JSON.stringify(logPath)};
function log(entry) {
  appendFileSync(logPath, JSON.stringify(entry) + '\\n');
}
function send(obj) {
  process.stdout.write(JSON.stringify(obj) + '\\n');
}
let leaseSeq = 0;
let coexistence = { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 };
const capabilities = ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'windows_list', 'windows_focus'];
send({ jsonrpc: '2.0', method: 'ready', params: { protocol: 'cua-kiki-bridge-test.v1', pid: process.pid, humanPanelToken: 'panel-secret-token-0123456789', capabilities } });
const rl = createInterface({ input: process.stdin });
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  log({ method: msg.method, params: msg.params });
  if (msg.method === 'shutdown') {
    send({ jsonrpc: '2.0', id: msg.id, result: true });
    process.exit(0);
    return;
  }
  let result;
  switch (msg.method) {
    case 'ping':
      result = { ok: true, protocol: 'cua-kiki-bridge-test.v1' };
      break;
    case 'status':
      result = { ok: true, ready: true, capabilities, coexistence };
      break;
    case 'setCoexistence':
      coexistence = {
        operation_mode: msg.params.operation_mode ?? coexistence.operation_mode,
        auto_yield: msg.params.auto_yield ?? coexistence.auto_yield,
        deadband_px: msg.params.deadband_px ?? coexistence.deadband_px,
      };
      result = { ok: true, capabilities, coexistence };
      break;
    case 'listMonitors':
      result = {
        monitors: [{
          index: 0,
          id: 'local:monitor-0',
          deviceName: 'DISPLAY1',
          primary: true,
          bounds: { x: 0, y: 0, width: 1920, height: 1080 },
          workArea: { x: 0, y: 0, width: 1920, height: 1040 },
          dpiX: 96,
          dpiY: 96,
          scaleFactor: 1,
        }],
        virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
        cursor: { x: 200, y: 200 },
        selfElevated: false,
      };
      break;
    case 'getCursorPos':
      result = { x: 200, y: 200 };
      break;
    case 'listWindows':
      result = { windows: [] };
      break;
    case 'focusWindow':
    case 'restoreWindow':
      result = { hwnd: msg.params.hwnd };
      break;
    case 'capture':
      result = {
        imageBase64: Buffer.from('BRIDGE_PNG').toString('base64'),
        mimeType: 'image/png',
        imageSize: { width: 240, height: 135 },
        logicalSize: { width: 1920, height: 1080 },
        targetOrigin: { x: 0, y: 0 },
        cropBounds: null,
        cursor: { x: 200, y: 200 },
        foregroundWindow: null,
        accessibility: [],
      };
      break;
    case 'mouseMove':
      result = { x: msg.params.screenX, y: msg.params.screenY };
      break;
    case 'mouseClick':
    case 'mouseDown':
    case 'mouseUp':
    case 'mouseDrag':
    case 'mouseScroll':
      result = {
        blocked: false,
        cursor: { x: msg.params.screenX ?? msg.params.endX ?? 0, y: msg.params.screenY ?? msg.params.endY ?? 0 },
      };
      break;
    case 'keyChord':
    case 'holdKey':
      result = { blocked: false };
      break;
    case 'typeText':
      result = { blocked: false, mode: msg.params.mode || 'unicode', length: String(msg.params.text || '').length };
      break;
    case 'clipboardGet':
      result = { text: 'bridge-clip' };
      break;
    case 'clipboardSet':
      result = { ok: true };
      break;
    case 'releaseAll':
      result = { ok: true };
      break;
    case 'stop':
      result = { ok: true, stopped: true };
      break;
    case 'resume':
      result = { ok: true };
      break;
    case 'acquireRemoteLease':
      leaseSeq += 1;
      result = {
        ok: true,
        lease: {
          lease_id: leaseSeq,
          holder: { owner: 'mcp', client: 'kiki-cua' },
          ttl_ms: msg.params.ttl_ms ?? null,
        },
      };
      break;
    case 'releaseRemoteLease':
      result = { ok: true, released: msg.params.leaseId || null };
      break;
    default:
      result = { ok: false, code: 'unsupported_method', message: 'Unsupported ' + msg.method };
  }
  send({ jsonrpc: '2.0', id: msg.id, result });
});
`;
  await writeFile(scriptPath, script, 'utf8');
  return { workDir, scriptPath, logPath, fakeBinaryPath };
}

test('coexistence settings normalization disables legacy 48px auto-yield by default and preserves explicit preferences', () => {
  const defaults = normalizeCuaSettings({});
  assert.equal(defaults.operationMode, 'preferred');
  assert.equal(defaults.autoYield, false);
  assert.equal(defaults.takeoverThresholdPx, 0);
  assert.equal(defaults.effectiveTakeoverThresholdPx, 0);
  assert.equal(defaults.localDriverBackend, 'auto');
  assert.equal(defaults.bridgeBinaryPath, '');

  const legacy48 = normalizeCuaSettings({ takeoverThresholdPx: 48 });
  assert.equal(legacy48.autoYield, false);
  assert.equal(legacy48.takeoverThresholdPx, 0);
  assert.equal(legacy48.effectiveTakeoverThresholdPx, 0);

  const explicitTrue = normalizeCuaSettings({ autoYield: true });
  assert.equal(explicitTrue.autoYield, true);
  assert.equal(explicitTrue.takeoverThresholdPx, 48);
  assert.equal(explicitTrue.effectiveTakeoverThresholdPx, 48);

  const explicitTrueCustom = normalizeCuaSettings({ autoYield: true, takeoverThresholdPx: 72 });
  assert.equal(explicitTrueCustom.autoYield, true);
  assert.equal(explicitTrueCustom.effectiveTakeoverThresholdPx, 72);

  const legacy32 = normalizeCuaSettings({ takeoverThresholdPx: 32 });
  assert.equal(legacy32.autoYield, true);
  assert.equal(legacy32.takeoverThresholdPx, 32);
  assert.equal(legacy32.effectiveTakeoverThresholdPx, 32);

  const suppressed = normalizeCuaSettings({ autoYield: false, takeoverThresholdPx: 32 });
  assert.equal(suppressed.autoYield, false);
  assert.equal(suppressed.takeoverThresholdPx, 0);
  assert.equal(suppressed.effectiveTakeoverThresholdPx, 0);

  const explicitModes = normalizeCuaSettings({
    operationMode: 'background_strict',
    localDriverBackend: 'rust-bridge',
    bridgeBinaryPath: '  /opt/cua/cua-kiki-bridge  ',
  });
  assert.equal(explicitModes.operationMode, 'background_strict');
  assert.equal(explicitModes.localDriverBackend, 'rust-bridge');
  assert.equal(explicitModes.bridgeBinaryPath, '/opt/cua/cua-kiki-bridge');

  assert.equal(normalizeCuaSettings({ operationMode: 'bogus' }).operationMode, 'preferred');
  assert.equal(normalizeCuaSettings({ localDriverBackend: 'bogus' }).localDriverBackend, 'auto');

  const schemaProps = CUA_SETTINGS_SCHEMA.schema.properties;
  assert.equal(schemaProps.operationMode.default, 'preferred');
  assert.deepEqual(schemaProps.operationMode.enum, ['preferred', 'background_strict', 'foreground', 'isolated']);
  assert.equal(schemaProps.autoYield.default, false);
  assert.equal(schemaProps.takeoverThresholdPx.default, 0);
  assert.equal(schemaProps.localDriverBackend.default, 'auto');
  assert.equal(schemaProps.bridgeBinaryPath.default, '');
  assert.equal(schemaProps.bridgeBinaryPath.advanced, true);
});

test('default and legacy takeoverThresholdPx=48 configurations ignore 1/48/200px physical mouse movement', async () => {
  const cases = [
    { name: 'default', settings: {} },
    { name: 'legacy48', settings: { takeoverThresholdPx: 48 } },
  ];
  for (const scenario of cases) {
    const workDir = await makeIsolatedTmpDir('coexist-off');
    const driver = createTestDriver();
    const service = createCuaService({
      localDriver: driver,
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
      dataDir: path.join(workDir, 'state'),
    });
    try {
      const setup = await service.executeTool('cua_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 500, y: 500 }],
        observeAfter: false,
      }, { settings: scenario.settings });
      assert.ok(!setup.isError, `${scenario.name} setup failed: ${setup.output}`);

      for (const delta of [1, 48, 200]) {
        const cursor = driver.state.cursor;
        driver.setPhysicalCursor(cursor.x + delta, cursor.y);
        const res = await service.executeTool('cua_act', {
          targetId: 'local:primary',
          actions: [
            { kind: 'click', x: 300, y: 300 },
            { kind: 'click', x: 310, y: 310 },
          ],
          observeAfter: false,
        }, { settings: scenario.settings });
        assert.ok(!res.isError, `${scenario.name} delta=${delta} interrupted: ${res.output}`);
        const parsed = JSON.parse(res.output);
        assert.equal(parsed.ok, true);
        assert.equal(parsed.executed, 2);
        assert.equal(parsed.takeoverActive, false);
        assert.notEqual(parsed.code, 'human_takeover_active');
      }

      assert.equal(driver.state.releasedCount, 0, `${scenario.name} must not release inputs`);
      assert.equal(driver.state.stopCalls, 0, `${scenario.name} must not send out-of-band stop`);
      const state = await service.handlePanelRequest('state', {}, { settings: scenario.settings });
      assert.equal(state.takeoverActive, false);
      assert.equal(state.controlledBy, 'agent');
      assert.equal(state.coexistence.takeoverThresholdPx, 0);
    } finally {
      await service.dispose();
      await rm(workDir, { recursive: true, force: true });
    }
  }
});

test('explicit autoYield and legacy non-default thresholds enable auto-yield while explicit false suppresses it', async () => {
  const scenarios = [
    { name: 'explicit-true-default-48-trip', settings: { autoYield: true }, movePx: 49, expectTrip: true, expectedThreshold: 48 },
    { name: 'explicit-true-custom-72-under', settings: { autoYield: true, takeoverThresholdPx: 72 }, movePx: 50, expectTrip: false, expectedThreshold: 72 },
    { name: 'explicit-true-custom-72-trip', settings: { autoYield: true, takeoverThresholdPx: 72 }, movePx: 90, expectTrip: true, expectedThreshold: 72 },
    { name: 'legacy-32-under', settings: { takeoverThresholdPx: 32 }, movePx: 20, expectTrip: false, expectedThreshold: 32 },
    { name: 'legacy-32-trip', settings: { takeoverThresholdPx: 32 }, movePx: 40, expectTrip: true, expectedThreshold: 32 },
    { name: 'explicit-false-suppresses-32', settings: { autoYield: false, takeoverThresholdPx: 32 }, movePx: 200, expectTrip: false, expectedThreshold: 0 },
  ];
  for (const scenario of scenarios) {
    const workDir = await makeIsolatedTmpDir('coexist-on');
    const driver = createTestDriver();
    const service = createCuaService({
      localDriver: driver,
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
      dataDir: path.join(workDir, 'state'),
    });
    try {
      const setup = await service.executeTool('cua_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 500, y: 500 }],
        observeAfter: false,
      }, { settings: scenario.settings });
      assert.ok(!setup.isError, `${scenario.name} setup failed: ${setup.output}`);
      const base = driver.state.cursor;
      driver.setPhysicalCursor(base.x + scenario.movePx, base.y);

      const res = await service.executeTool('cua_act', {
        targetId: 'local:primary',
        actions: [
          { kind: 'click', x: 300, y: 300 },
          { kind: 'click', x: 310, y: 310 },
        ],
        observeAfter: false,
      }, { settings: scenario.settings });

      if (scenario.expectTrip) {
        assert.equal(res.isError, true, `${scenario.name} expected auto-yield trip: ${res.output}`);
        const parsed = JSON.parse(res.output);
        assert.equal(parsed.code, 'human_takeover_active');
        assert.equal(parsed.executed, 0);
        assert.equal(parsed.thresholdPx, scenario.expectedThreshold);
        assert.ok(parsed.displacementPx > scenario.expectedThreshold);
        assert.ok(driver.state.releasedCount >= 1);
        assert.ok(driver.state.stopCalls >= 1);
        const state = await service.handlePanelRequest('state', {}, { settings: scenario.settings });
        assert.equal(state.takeoverActive, true);
        assert.equal(state.controlledBy, 'human');
      } else {
        assert.ok(!res.isError, `${scenario.name} unexpected auto-yield: ${res.output}`);
        const parsed = JSON.parse(res.output);
        assert.equal(parsed.ok, true);
        assert.equal(parsed.executed, 2);
        assert.equal(parsed.takeoverActive, false);
        assert.equal(driver.state.releasedCount, 0);
        assert.equal(driver.state.stopCalls, 0);
        const state = await service.handlePanelRequest('state', {}, { settings: scenario.settings });
        assert.equal(state.takeoverActive, false);
        assert.equal(state.controlledBy, 'agent');
        assert.equal(state.coexistence.takeoverThresholdPx, scenario.expectedThreshold);
      }
    } finally {
      await service.dispose();
      await rm(workDir, { recursive: true, force: true });
    }
  }
});

test('manual takeover lock and Computer Preview identity stay authoritative while auto-yield is off', async () => {
  const workDir = await makeIsolatedTmpDir('manual-lock');
  const driver = createTestDriver();
  const service = createCuaService({
    localDriver: driver,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    const lockRes = await service.executeTool('cua_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: true,
      reason: 'manual lock',
    }, { settings: {} });
    assert.ok(!lockRes.isError, lockRes.output);
    const lockJson = JSON.parse(lockRes.output);
    assert.equal(lockJson.takeoverActive, true);
    assert.equal(lockJson.controlledBy, 'human');
    assert.equal(driver.state.releasedCount, 1);
    assert.equal(driver.state.stopCalls, 1);

    const forgedAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 300, y: 300 }],
      observeAfter: false,
      overrideHumanTakeover: true,
      fromHumanPanel: true,
    }, { settings: {} });
    assert.equal(forgedAct.isError, true);
    assert.equal(JSON.parse(forgedAct.output).code, 'human_takeover_active');
    assert.equal(driver.state.clickCalls, 0);

    const forgedUnlock = await service.executeTool('cua_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: false,
      fromHumanPanel: true,
    }, { settings: {} });
    assert.equal(forgedUnlock.isError, true);
    assert.equal(JSON.parse(forgedUnlock.output).code, 'human_takeover_active');

    const forgedPanelUnlock = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false, fromHumanPanel: true },
      {},
      {},
    );
    assert.equal(forgedPanelUnlock.ok, false);
    assert.equal(forgedPanelUnlock.code, 'human_takeover_active');

    const released = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(released.ok, true);
    assert.equal(released.takeoverActive, false);
    assert.equal(driver.state.resumeCalls, 1);

    const panelLock = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: true },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(panelLock.ok, true);
    assert.equal(panelLock.takeoverActive, true);
    assert.equal(driver.state.stopCalls, 2);

    const defaultState = await service.handlePanelRequest('state', {}, { settings: {} });
    assert.deepEqual(defaultState.coexistence, {
      operationMode: 'preferred',
      autoYield: false,
      takeoverThresholdPx: 0,
    });
    assert.equal(defaultState.driverBackend, 'legacy');

    const configuredState = await service.handlePanelRequest('state', {}, {
      settings: { operationMode: 'background_strict', autoYield: true },
    });
    assert.deepEqual(configuredState.coexistence, {
      operationMode: 'background_strict',
      autoYield: true,
      takeoverThresholdPx: 48,
    });
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('createRustBridge speaks line-delimited JSON-RPC over a real mock subprocess and resolves binary path priority', async () => {
  const fixture = await createMockBridgeFixture();
  try {
    const otherBin = path.join(fixture.workDir, 'env-bridge');
    await writeFile(otherBin, '', 'utf8');
    const artifactRepo = path.join(fixture.workDir, 'repo');
    const artifactPath = path.join(
      artifactRepo,
      'target',
      'debug',
      process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge',
    );
    await mkdir(path.dirname(artifactPath), { recursive: true });
    await writeFile(artifactPath, '', 'utf8');
    const crateArtifactRepo = path.join(fixture.workDir, 'crate-repo');
    const crateArtifactPath = path.join(
      crateArtifactRepo,
      'crates',
      'cua-kiki-bridge',
      'target',
      'debug',
      process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge',
    );
    await mkdir(path.dirname(crateArtifactPath), { recursive: true });
    await writeFile(crateArtifactPath, '', 'utf8');

    assert.equal(
      resolveRustBridgeBinaryPath({
        binaryPath: fixture.fakeBinaryPath,
        env: { RUSTCUA_KIKI_BRIDGE_BIN: otherBin },
        hostPlatform: process.platform,
        repoRoot: artifactRepo,
      }),
      fixture.fakeBinaryPath,
    );
    assert.equal(
      resolveRustBridgeBinaryPath({
        binaryPath: '',
        env: { RUSTCUA_KIKI_BRIDGE_BIN: otherBin },
        hostPlatform: process.platform,
        repoRoot: artifactRepo,
      }),
      otherBin,
    );
    assert.equal(
      resolveRustBridgeBinaryPath({
        binaryPath: '',
        env: {},
        hostPlatform: process.platform,
        repoRoot: artifactRepo,
      }),
      artifactPath,
    );
    assert.equal(
      resolveRustBridgeBinaryPath({
        binaryPath: '',
        env: {},
        hostPlatform: process.platform,
        repoRoot: crateArtifactRepo,
      }),
      crateArtifactPath,
    );
    assert.equal(
      resolveConfiguredRustBridgeBinary({
        binaryPath: path.join(fixture.workDir, 'missing-binary'),
        env: { RUSTCUA_KIKI_BRIDGE_BIN: otherBin },
      }),
      otherBin,
    );
    assert.equal(
      resolveConfiguredRustBridgeBinary({
        binaryPath: path.join(fixture.workDir, 'missing-binary'),
        env: {},
      }),
      '',
    );

    const spawnCalls = [];
    const bridge = createRustBridge({
      binaryPath: fixture.fakeBinaryPath,
      env: {},
      hostPlatform: process.platform,
      repoRoot: path.join(fixture.workDir, 'empty-repo'),
      idleTimeoutMs: 0,
      spawnProcess: (exe, args, opts) => {
        spawnCalls.push({ exe, args });
        return spawn(process.execPath, [fixture.scriptPath], opts);
      },
    });

    assert.equal(bridge.isReady(), false);
    const ping = await bridge.warmup();
    assert.deepEqual(ping, { ok: true, protocol: 'cua-kiki-bridge-test.v1' });
    assert.equal(bridge.isReady(), true);
    const readyInfo = bridge.getReadyInfo();
    assert.equal(readyInfo.protocol, 'cua-kiki-bridge-test.v1');

    const status = await bridge.status();
    assert.equal(status.ok, true);
    assert.equal(status.ready, true);

    const coexistence = await bridge.setCoexistence({
      operationMode: 'background_strict',
      autoYield: true,
      takeoverThresholdPx: 32,
    });
    assert.deepEqual(coexistence.coexistence, {
      operation_mode: 'background_strict',
      auto_yield: true,
      deadband_px: 32,
    });

    const captured = await bridge.capture({ maxWidth: 240, maxHeight: 135, overlay: 'none' });
    assert.equal(Buffer.from(captured.imageBase64, 'base64').toString('utf8'), 'BRIDGE_PNG');
    assert.deepEqual(captured.imageSize, { width: 240, height: 135 });

    const clickResult = await bridge.mouseClick({
      screenX: 12,
      screenY: 34,
      button: 'right',
      count: 2,
      modifiers: ['ctrl'],
    });
    assert.deepEqual(clickResult.cursor, { x: 12, y: 34 });

    const released = await bridge.releaseAllInputs();
    assert.equal(released.ok, true);
    const stopped = await bridge.stop({ reason: 'human_takeover' });
    assert.equal(stopped.stopped, true);
    const resumed = await bridge.resume();
    assert.equal(resumed.ok, true);

    const lease = await bridge.acquireRemoteLease({
      providerId: 'remote-provider',
      targetId: 'remote:t1',
      action: 'act',
      route: '/v1/act',
    });
    assert.equal(lease.ok, true);
    assert.equal(lease.lease.lease_id, 1);
    assert.equal(lease.lease.holder.owner, 'mcp');
    const releaseRes = await bridge.releaseRemoteLease({ leaseId: lease.lease.lease_id });
    assert.equal(releaseRes.ok, true);

    await bridge.dispose();
    assert.equal(bridge.isReady(), false);

    const logLines = (await readFile(fixture.logPath, 'utf8'))
      .trim()
      .split('\n')
      .map((line) => JSON.parse(line));
    assert.deepEqual(logLines.map((entry) => entry.method), [
      'ping',
      'status',
      'setCoexistence',
      'capture',
      'mouseClick',
      'releaseAll',
      'stop',
      'resume',
      'acquireRemoteLease',
      'releaseRemoteLease',
      'shutdown',
    ]);
    assert.equal(logLines.find((e) => e.method === 'capture').params.maxWidth, 240);
    assert.deepEqual(logLines.find((e) => e.method === 'mouseClick').params, {
      screenX: 12,
      screenY: 34,
      button: 'right',
      count: 2,
      modifiers: ['ctrl'],
    });
    assert.deepEqual(logLines.find((e) => e.method === 'stop').params, { reason: 'human_takeover' });
    assert.deepEqual(logLines.find((e) => e.method === 'setCoexistence').params, {
      operation_mode: 'background_strict',
      auto_yield: true,
      deadband_px: 32,
    });
    assert.equal(logLines.find((e) => e.method === 'acquireRemoteLease').params.providerId, 'remote-provider');
    assert.equal(logLines.find((e) => e.method === 'releaseRemoteLease').params.leaseId, 1);

    assert.deepEqual(spawnCalls[0], { exe: fixture.fakeBinaryPath, args: [] });

    const missingBridge = createRustBridge({
      binaryPath: '',
      env: {},
      hostPlatform: process.platform,
      repoRoot: path.join(fixture.workDir, 'empty-repo'),
      spawnProcess: (exe, args, opts) => spawn(process.execPath, [fixture.scriptPath], opts),
    });
    await assert.rejects(() => missingBridge.warmup(), /binary not found/);
    await missingBridge.dispose();
  } finally {
    await rm(fixture.workDir, { recursive: true, force: true });
  }
});

test('local driver backend auto/rust/legacy binding and safe switch ordering with failure rollback', async () => {
  const fixture = await createMockBridgeFixture();
  try {
    // auto selects rust-bridge only when bridgeBinaryPath/env points to an existing file
    const autoEvents = [];
    const autoService = createCuaService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'auto-bus') },
      dataDir: path.join(fixture.workDir, 'auto-state'),
      legacyDriverFactory: () => {
        autoEvents.push('legacy:factory');
        return createLoggedFactoryDriver('legacy', autoEvents);
      },
      rustBridgeFactory: ({ binaryPath }) => {
        autoEvents.push(`rust:factory:${binaryPath}`);
        return createLoggedFactoryDriver('rust', autoEvents);
      },
    });
    try {
      await autoService.handlePanelRequest('state', {}, {
        settings: { localDriverBackend: 'auto', bridgeBinaryPath: fixture.fakeBinaryPath },
      });
      assert.equal(autoService.getLocalDriverBackend(), 'rust-bridge');
      assert.ok(autoEvents.includes(`rust:factory:${fixture.fakeBinaryPath}`));
    } finally {
      await autoService.dispose();
    }

    const fallbackEvents = [];
    const fallbackService = createCuaService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'fallback-bus'), RUSTCUA_KIKI_BRIDGE_BIN: '' },
      dataDir: path.join(fixture.workDir, 'fallback-state'),
      legacyDriverFactory: () => {
        fallbackEvents.push('legacy:factory');
        return createLoggedFactoryDriver('legacy', fallbackEvents);
      },
      rustBridgeFactory: () => {
        fallbackEvents.push('rust:factory');
        return createLoggedFactoryDriver('rust', fallbackEvents);
      },
    });
    try {
      await fallbackService.handlePanelRequest('state', {}, {
        settings: { localDriverBackend: 'auto', bridgeBinaryPath: path.join(fixture.workDir, 'no-such-binary') },
      });
      assert.equal(fallbackService.getLocalDriverBackend(), 'legacy');
      assert.deepEqual(fallbackEvents, ['legacy:factory']);
    } finally {
      await fallbackService.dispose();
    }

    // Safe switch order: stop old writer -> releaseAllInputs -> dispose -> warmup new driver
    const events = [];
    let legacySeq = 0;
    const service = createCuaService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'switch-bus') },
      dataDir: path.join(fixture.workDir, 'switch-state'),
      legacyDriverFactory: () => {
        legacySeq += 1;
        events.push(`legacy-${legacySeq}:factory`);
        return createLoggedFactoryDriver(`legacy-${legacySeq}`, events);
      },
      rustBridgeFactory: () => {
        events.push('rust:factory');
        return createLoggedFactoryDriver('rust', events);
      },
    });
    try {
      const initialSettings = {
        localDriverBackend: 'legacy',
        bridgeBinaryPath: fixture.fakeBinaryPath,
      };
      await service.handlePanelRequest('state', {}, { settings: initialSettings });
      assert.equal(service.getLocalDriverBackend(), 'legacy');
      events.length = 0;

      const switched = await service.switchLocalDriver('rust-bridge');
      assert.equal(switched.ok, true);
      assert.equal(switched.switched, true);
      assert.equal(switched.driverBackend, 'rust-bridge');
      assert.deepEqual(events, [
        'legacy-1:stop',
        'legacy-1:releaseAllInputs',
        'legacy-1:dispose',
        'rust:factory',
        'rust:warmup',
      ]);

      events.length = 0;
      const state = await service.handlePanelRequest('state', {}, {});
      assert.equal(state.driverBackend, 'rust-bridge');
      assert.deepEqual(events, []);

      const back = await service.switchLocalDriver('legacy');
      assert.equal(back.ok, true);
      assert.equal(back.switched, true);
      assert.equal(back.driverBackend, 'legacy');
      assert.deepEqual(events, [
        'rust:stop',
        'rust:releaseAllInputs',
        'rust:dispose',
        'legacy-2:factory',
        'legacy-2:warmup',
      ]);
      assert.equal(service.getLocalDriverBackend(), 'legacy');

      await assert.rejects(() => service.switchLocalDriver('bogus'), /Unsupported localDriverBackend/);
    } finally {
      await service.dispose();
    }

    // Failure rollback: new driver fails to start -> previous driver restored and usable
    const rollbackEvents = [];
    let rollbackLegacySeq = 0;
    const rollbackService = createCuaService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'rollback-bus') },
      dataDir: path.join(fixture.workDir, 'rollback-state'),
      legacyDriverFactory: () => {
        rollbackLegacySeq += 1;
        const label = `legacy-${rollbackLegacySeq}`;
        rollbackEvents.push(`${label}:factory`);
        return createLoggedFactoryDriver(label, rollbackEvents);
      },
      rustBridgeFactory: () => {
        rollbackEvents.push('rust-bad:factory');
        return createLoggedFactoryDriver('rust-bad', rollbackEvents, { failWarmup: true });
      },
    });
    try {
      const settings = {
        localDriverBackend: 'legacy',
        bridgeBinaryPath: fixture.fakeBinaryPath,
      };
      await rollbackService.handlePanelRequest('state', {}, { settings });
      assert.equal(rollbackService.getLocalDriverBackend(), 'legacy');
      rollbackEvents.length = 0;

      await assert.rejects(
        () => rollbackService.switchLocalDriver('rust-bridge'),
        (err) => err?.code === 'local_driver_switch_failed' && /warmup failed/.test(err.message) && /restored "legacy"/.test(err.message),
      );
      assert.deepEqual(rollbackEvents, [
        'legacy-1:stop',
        'legacy-1:releaseAllInputs',
        'legacy-1:dispose',
        'rust-bad:factory',
        'rust-bad:warmup',
        'rust-bad:releaseAllInputs',
        'rust-bad:dispose',
        'legacy-2:factory',
        'legacy-2:warmup',
      ]);
      assert.equal(rollbackService.getLocalDriverBackend(), 'legacy');
      const stateAfterRollback = await rollbackService.handlePanelRequest('state', {}, { settings });
      assert.equal(stateAfterRollback.ok, true);
      assert.equal(stateAfterRollback.driverBackend, 'legacy');
    } finally {
      await rollbackService.dispose();
    }
  } finally {
    await rm(fixture.workDir, { recursive: true, force: true });
  }
});

test('remote act acquires and releases execution authority while preview and observe never occupy write leases', async () => {
  const workDir = await makeIsolatedTmpDir('remote-authority');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  const recordedActs = [];
  const recordedObserves = [];
  let listTargetsCalls = 0;
  let remoteTakeover = false;

  const providerServer = await createCuaProviderServer({
    providerId: 'kiki-authority-remote',
    displayName: 'Authority Remote Provider',
    busDir,
    humanPanelToken: 'h'.repeat(32),
    handlers: {
      async listTargets() {
        listTargetsCalls += 1;
        return [{
          id: 'remote:r1',
          providerId: 'kiki-authority-remote',
          kind: 'remote-desktop',
          label: 'Remote Authority Target',
          platform: 'desktop',
          online: true,
          takeoverActive: remoteTakeover,
          controlledBy: remoteTakeover ? 'human' : 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot', 'click', 'type', 'takeover'],
        }];
      },
      async observe(body) {
        recordedObserves.push(body);
        const png = createSyntheticSurfacePng(320, 180, { x: 160, y: 90, radius: 10 });
        return {
          ok: true,
          targetId: body.targetId,
          capturedAtMs: Date.now(),
          mimeType: 'image/png',
          imageBase64: png.toString('base64'),
          imageSize: { width: 320, height: 180 },
          logicalSize: { width: 1280, height: 720 },
          cursor: { x: 160, y: 90 },
          takeoverActive: remoteTakeover,
          controlledBy: remoteTakeover ? 'human' : 'agent',
          accessibility: [],
        };
      },
      async act(body) {
        recordedActs.push(body);
        if (remoteTakeover && !body.overrideHumanTakeover) {
          return { ok: false, code: 'human_takeover_active', message: 'Locked', takeoverActive: true };
        }
        return {
          ok: true,
          targetId: body.targetId,
          executed: body.actions.length,
          results: body.actions.map((a) => ({ kind: a.kind, ok: true })),
        };
      },
      async takeover(body) {
        remoteTakeover = Boolean(body.active);
        return {
          ok: true,
          targetId: body.targetId,
          takeoverActive: remoteTakeover,
          controlledBy: remoteTakeover ? 'human' : 'agent',
        };
      },
    },
  });

  const driver = createTestDriver({ withAuthority: true });
  const service = createCuaService({
    localDriver: driver,
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
  });

  try {
    const settings = { operationMode: 'preferred', autoYield: false };
    const actBody = {
      targetId: 'remote:r1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    };
    const actRes = await service.executeTool('cua_act', actBody, { settings });
    assert.ok(!actRes.isError, actRes.output);
    assert.equal(recordedActs.length, 1);
    assert.deepEqual(recordedActs[0], {
      targetId: 'remote:r1',
      coordinateMode: 'normalized_1000',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      overrideHumanTakeover: false,
    });
    assert.equal('authorization' in recordedActs[0], false);
    assert.equal(driver.leaseCalls.acquire.length, 1);
    assert.equal(driver.leaseCalls.acquire[0].action, 'act');
    assert.equal(driver.leaseCalls.acquire[0].method, 'POST');
    assert.equal(driver.leaseCalls.acquire[0].route, '/v1/act');
    assert.equal(driver.leaseCalls.acquire[0].providerId, 'kiki-authority-remote');
    assert.equal(driver.leaseCalls.acquire[0].targetId, 'remote:r1');
    assert.equal(driver.leaseCalls.acquire[0].operationMode, 'preferred');
    assert.equal(driver.leaseCalls.acquire[0].autoYield, false);
    assert.equal(driver.leaseCalls.acquire[0].takeoverThresholdPx, 0);
    assert.equal(driver.leaseCalls.acquire[0].clientId, 'kiki-agent:1');
    assert.equal(driver.leaseCalls.acquire[0].client_id, 'kiki-agent:1');
    assert.equal(driver.leaseCalls.acquire[0].target_id, 'remote:r1');
    assert.equal(driver.leaseCalls.release.length, 1);
    const releasePayload = driver.leaseCalls.release[0];
    assert.equal(releasePayload.lease_id, 1);
    assert.equal(releasePayload.leaseId, 1);
    assert.equal(releasePayload.clientId, 'kiki-agent:1');
    assert.equal(releasePayload.client_id, 'kiki-agent:1');
    assert.equal(releasePayload.targetId, 'remote:r1');
    assert.equal(releasePayload.target_id, 'remote:r1');
    assert.deepEqual(
      Object.keys(releasePayload).sort(),
      ['clientId', 'client_id', 'leaseId', 'lease_id', 'targetId', 'target_id'],
    );

    // Denied authority returns structured rejection without sending /v1/act
    const actsBeforeDenied = recordedActs.length;
    const acquiresBeforeDenied = driver.leaseCalls.acquire.length;
    driver.setAcquireBehavior('deny');
    const denied = await service.executeTool('cua_act', actBody, { settings });
    assert.equal(denied.isError, true);
    const deniedJson = JSON.parse(denied.output);
    assert.equal(deniedJson.code, 'authority_lease_denied');
    assert.equal(deniedJson.authorizationDenied, true);
    assert.equal(deniedJson.remoteRequestSent, false);
    assert.equal(recordedActs.length, actsBeforeDenied);
    assert.equal(driver.leaseCalls.acquire.length, acquiresBeforeDenied + 1);

    driver.setAcquireBehavior('throw');
    const thrownDenied = await service.executeTool('cua_act', actBody, { settings });
    assert.equal(thrownDenied.isError, true);
    assert.equal(JSON.parse(thrownDenied.output).code, 'authority_unavailable');
    assert.equal(recordedActs.length, actsBeforeDenied);
    driver.setAcquireBehavior('allow');

    // Preview/observe/targets never acquire write leases
    const acquireBeforePreview = driver.leaseCalls.acquire.length;
    const releaseBeforePreview = driver.leaseCalls.release.length;
    const observesBefore = recordedObserves.length;
    const targetsBefore = listTargetsCalls;
    const observed = await service.executeTool('cua_observe', {
      targetId: 'remote:r1',
      maxWidth: 320,
      maxHeight: 180,
    }, { settings, imageIn: false });
    assert.ok(observed.output);
    const targetsRes = await service.executeTool('cua_targets', { action: 'list' }, { settings });
    assert.ok(!targetsRes.isError);
    const stateRes = await service.handlePanelRequest('state', { fast: true }, { settings });
    assert.equal(stateRes.ok, true);
    const frameRes = await service.handlePanelRequest('frame', { targetId: 'remote:r1' }, { settings });
    assert.equal(frameRes.ok, true);
    assert.ok(recordedObserves.length > observesBefore);
    assert.ok(listTargetsCalls > targetsBefore);
    assert.equal(driver.leaseCalls.acquire.length, acquireBeforePreview);
    assert.equal(driver.leaseCalls.release.length, releaseBeforePreview);
  } finally {
    await service.dispose();
    await providerServer.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('four-tool compact surface, manifest sync, path-leak, and emoji invariants hold', async () => {
  assert.equal(definitions.length, 4);
  assert.deepEqual(
    definitions.map((d) => [d.name, d.disclosure]),
    [
      ['cua_targets', 'inline'],
      ['cua_observe', 'inline'],
      ['cua_act', 'inline'],
      ['cua_windows', 'deferred'],
    ],
  );
  assert.equal(definitions.filter((d) => d.disclosure === 'inline').length, 3);
  assert.equal(definitions.filter((d) => d.disclosure === 'deferred').length, 1);

  const syncCheck = spawnSync(
    process.execPath,
    [path.join(pluginRoot, 'scripts/sync-manifest.mjs'), '--check'],
    { encoding: 'utf8' },
  );
  assert.equal(syncCheck.status, 0, syncCheck.stderr || syncCheck.stdout);

  const manifest = JSON.parse(await readFile(path.join(pluginRoot, 'kimi.plugin.json'), 'utf8'));
  assert.deepEqual(manifest['x-kiki'].tools, definitions);
  assert.deepEqual(manifest['x-kiki'].settings, CUA_SETTINGS_SCHEMA);

  const allowedKeys = new Set([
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
  for (const [key, prop] of Object.entries(CUA_SETTINGS_SCHEMA.schema.properties)) {
    assert.ok(['string', 'boolean', 'number'].includes(prop.type), `${key} type must be string|boolean|number`);
    for (const propKey of Object.keys(prop)) {
      assert.ok(allowedKeys.has(propKey), `Unsupported settings key ${propKey} on ${key}`);
    }
  }

  const files = await packageFiles(pluginRoot);
  assert.ok(files.includes('lib/rust-bridge.mjs'), 'Expected lib/rust-bridge.mjs in packaged files');
  for (const rel of files) {
    const text = await readFile(path.join(pluginRoot, rel), 'utf8');
    assert.doesNotMatch(text, /C:\\Programs|C:\/Programs|C:\\Users|C:\/Users/i, `Leak in ${rel}`);
    assert.doesNotMatch(text, /\p{Extended_Pictographic}/u, `Emoji in ${rel}`);
  }

  const panelHtml = await readFile(path.join(pluginRoot, 'panel.html'), 'utf8');
  assert.doesNotMatch(panelHtml, /\p{Extended_Pictographic}/u);
  assert.doesNotMatch(panelHtml, /data may be stale|results may be incomplete|数据可能已过期|结果可能不完整|仅供预览/i);
  assert.doesNotMatch(panelHtml, /\b(?:localStorage|sessionStorage)\./);
  assert.match(panelHtml, /safeStorage/);
  assert.match(panelHtml, /execCommand\('copy'\)/);
  assert.match(panelHtml, /object-fit:\s*contain/);
  assert.match(panelHtml, /URLSearchParams\(window\.location\.search\)\.get\('theme'\)/);
  assert.match(panelHtml, /Takeover Control/);
  assert.match(panelHtml, /Alt\+T/);
  assert.match(panelHtml, /modeHint/);
  assert.match(panelHtml, /res\.coexistence/);
  assert.match(panelHtml, /res\.driverBackend/);
});
