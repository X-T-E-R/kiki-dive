import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import http from 'node:http';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import { createCuaService } from '../lib/cua-service.mjs';
import { CUA_SETTINGS_SCHEMA, definitions, normalizeCuaSettings } from '../lib/definitions.mjs';
import { createSyntheticSurfacePng } from '../lib/png-utils.mjs';
import { computeRemoteActTimeoutBudgetMs, createCuaProviderServer } from '../lib/provider-bus.mjs';
import { createRustBridge } from '../lib/rust-bridge.mjs';

const tempBaseDir = path.join(os.tmpdir(), 'kiki-cua-test-r1');

async function makeIsolatedTmpDir(prefix) {
  await mkdir(tempBaseDir, { recursive: true });
  return mkdtemp(path.join(tempBaseDir, `${prefix}-`));
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function createInstrumentedDriver(options = {}) {
  const png = createSyntheticSurfacePng(96, 54, { x: 48, y: 27, radius: 8 });
  const state = {
    ready: options.ready ?? true,
    cursor: { ...(options.cursor || { x: 200, y: 200 }) },
    events: [],
    calls: [],
    behaviors: { ...(options.behaviors || {}) },
    policy: null,
    leaseSeq: 0,
    leases: new Map(),
    leaseErrors: [],
    releasedCount: 0,
  };

  function record(method, args, opts) {
    state.events.push(method);
    state.calls.push({ method, args, opts });
  }

  function hasBehavior(method) {
    return Object.prototype.hasOwnProperty.call(state.behaviors, method);
  }

  async function behavior(method, args, opts) {
    return state.behaviors[method](args, opts, state);
  }

  const driver = {
    ...(options.backend ? { backend: options.backend } : {}),
    get state() {
      return state;
    },
    count(method) {
      return state.calls.filter((c) => c.method === method).length;
    },
    lastCall(method) {
      return [...state.calls].reverse().find((c) => c.method === method) || null;
    },
    setReady(value) {
      state.ready = Boolean(value);
    },
    isReady: () => state.ready,
    async listMonitors() {
      record('listMonitors');
      if (options.listMonitorsDelayMs) await sleep(options.listMonitorsDelayMs);
      if (hasBehavior('listMonitors')) return behavior('listMonitors');
      return {
        monitors: options.monitors || [{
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
        cursor: { ...state.cursor },
        selfElevated: false,
      };
    },
    async getCursorPos() {
      record('getCursorPos');
      if (hasBehavior('getCursorPos')) return behavior('getCursorPos');
      return { ...state.cursor };
    },
    async listWindows(query = '') {
      record('listWindows', { query });
      if (hasBehavior('listWindows')) return behavior('listWindows', query);
      return {
        windows: [{
          hwnd: '0x100',
          windowId: '0x100',
          title: 'Mock Window',
          processId: 1234,
          processName: 'mock',
          bounds: { x: 0, y: 0, width: 800, height: 600 },
          dpi: 96,
          scaleFactor: 1,
          isMinimized: false,
          isMaximized: false,
          isForeground: true,
          isElevated: false,
        }],
      };
    },
    async focusWindow(hwnd, opts) {
      record('focusWindow', { hwnd }, opts);
      if (hasBehavior('focusWindow')) return behavior('focusWindow', hwnd, opts);
      return { hwnd, windowId: hwnd, title: 'Mock Window', bounds: { x: 0, y: 0, width: 800, height: 600 }, scaleFactor: 1, dpi: 96, isForeground: true };
    },
    async restoreWindow(hwnd, opts) {
      record('restoreWindow', { hwnd }, opts);
      if (hasBehavior('restoreWindow')) return behavior('restoreWindow', hwnd, opts);
      return { hwnd, windowId: hwnd, title: 'Mock Window', bounds: { x: 0, y: 0, width: 800, height: 600 }, scaleFactor: 1, dpi: 96, isMinimized: false };
    },
    async capture(args, opts) {
      record('capture', args, opts);
      if (hasBehavior('capture')) return behavior('capture', args, opts);
      return {
        imageBase64: png.toString('base64'),
        mimeType: 'image/png',
        imageSize: { width: 96, height: 54 },
        logicalSize: { width: args?.targetW || 1920, height: args?.targetH || 1080 },
        targetOrigin: { x: args?.originX || 0, y: args?.originY || 0 },
        cropBounds: null,
        cursor: { ...state.cursor },
        foregroundWindow: null,
        accessibility: [],
      };
    },
    async mouseMove(screenX, screenY, opts) {
      record('mouseMove', { screenX, screenY }, opts);
      if (hasBehavior('mouseMove')) return behavior('mouseMove', { screenX, screenY }, opts);
      state.cursor = { x: screenX, y: screenY };
      return { ...state.cursor };
    },
    async mouseClick(args, opts) {
      record('mouseClick', args, opts);
      if (hasBehavior('mouseClick')) return behavior('mouseClick', args, opts);
      state.cursor = { x: args.screenX, y: args.screenY };
      return { blocked: false, cursor: { ...state.cursor } };
    },
    async mouseDown(args, opts) {
      record('mouseDown', args, opts);
      if (hasBehavior('mouseDown')) return behavior('mouseDown', args, opts);
      if (args.hasCoords) state.cursor = { x: args.screenX, y: args.screenY };
      return { blocked: false, cursor: { ...state.cursor } };
    },
    async mouseUp(args, opts) {
      record('mouseUp', args, opts);
      if (hasBehavior('mouseUp')) return behavior('mouseUp', args, opts);
      if (args.hasCoords) state.cursor = { x: args.screenX, y: args.screenY };
      return { blocked: false, cursor: { ...state.cursor } };
    },
    async mouseDrag(args, opts) {
      record('mouseDrag', args, opts);
      if (hasBehavior('mouseDrag')) return behavior('mouseDrag', args, opts);
      state.cursor = { x: args.endX, y: args.endY };
      return { blocked: false, cursor: { ...state.cursor } };
    },
    async mouseScroll(args, opts) {
      record('mouseScroll', args, opts);
      if (hasBehavior('mouseScroll')) return behavior('mouseScroll', args, opts);
      return { blocked: false, cursor: { ...state.cursor } };
    },
    async keyChord(keys, opts) {
      record('keyChord', { keys }, opts);
      if (hasBehavior('keyChord')) return behavior('keyChord', keys, opts);
      return { blocked: false };
    },
    async holdKey(key, durationMs, opts) {
      record('holdKey', { key, durationMs }, opts);
      if (hasBehavior('holdKey')) return behavior('holdKey', { key, durationMs }, opts);
      return { blocked: false };
    },
    async typeText(args, opts) {
      record('typeText', args, opts);
      if (hasBehavior('typeText')) return behavior('typeText', args, opts);
      return { blocked: false, mode: args.mode || 'unicode', length: String(args.text ?? '').length };
    },
    async clipboardGet(opts) {
      record('clipboardGet', undefined, opts);
      if (hasBehavior('clipboardGet')) return behavior('clipboardGet', undefined, opts);
      return { text: 'mock-clipboard' };
    },
    async clipboardSet(text, opts) {
      record('clipboardSet', { text }, opts);
      if (hasBehavior('clipboardSet')) return behavior('clipboardSet', text, opts);
      return { ok: true };
    },
    async stop(args, opts) {
      record('stop', args, opts);
      if (hasBehavior('stop')) return behavior('stop', args, opts);
      return { ok: true, stopped: true };
    },
    async resume(opts) {
      record('resume', undefined, opts);
      if (hasBehavior('resume')) return behavior('resume', undefined, opts);
      return { ok: true };
    },
    async releaseAllInputs(opts) {
      record('releaseAllInputs', undefined, opts);
      state.releasedCount += 1;
      if (hasBehavior('releaseAllInputs')) return behavior('releaseAllInputs', undefined, opts);
      return { ok: true };
    },
    async dispose() {
      record('dispose');
      if (hasBehavior('dispose')) return behavior('dispose');
    },
  };

  if (options.noSetCoexistence !== true) {
    driver.setCoexistence = async (policy, opts) => {
      record('setCoexistence', policy, opts);
      if (hasBehavior('setCoexistence')) return behavior('setCoexistence', policy, opts);
      state.policy = {
        operation_mode: policy.operationMode,
        auto_yield: policy.autoYield,
        deadband_px: policy.takeoverThresholdPx,
      };
      return { ok: true, coexistence: { ...state.policy } };
    };
  }

  if (options.withStatus === true) {
    driver.status = async (opts) => {
      record('status', undefined, opts);
      if (hasBehavior('status')) return behavior('status', undefined, opts);
      const policy = state.policy || { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 };
      return { ok: true, coexistence: { ...policy } };
    };
  }

  if (options.readyCapabilities !== undefined || options.readyInfo !== undefined) {
    driver.getReadyInfo = () => ({
      ...(options.readyInfo || {}),
      ...(options.readyCapabilities !== undefined ? { capabilities: [...options.readyCapabilities] } : {}),
    });
  }

  if (options.withLease !== false) {
    driver.acquireRemoteLease = async (request = {}, opts) => {
      record('acquireRemoteLease', request, opts);
      if (hasBehavior('acquireRemoteLease')) return behavior('acquireRemoteLease', request, opts);
      state.leaseSeq += 1;
      const leaseId = state.leaseSeq;
      const lease = {
        lease_id: leaseId,
        holder: { owner: 'mcp', client: request.clientId || request.client_id || 'kiki-cua' },
        target_id: request.targetId ?? request.target_id ?? null,
        ttl_ms: 30_000,
      };
      state.leases.set(leaseId, {
        leaseId,
        clientId: request.clientId,
        client_id: request.client_id,
        targetId: request.targetId,
        target_id: request.target_id,
      });
      return { ok: true, lease };
    };
    if (options.withReleaseLease !== false) {
      driver.releaseRemoteLease = async (payload = {}, opts) => {
        record('releaseRemoteLease', payload, opts);
        if (hasBehavior('releaseRemoteLease')) return behavior('releaseRemoteLease', payload, opts);
        const leaseId = payload.leaseId ?? payload.lease_id ?? payload.lease?.lease_id ?? null;
        const held = state.leases.get(leaseId);
        if (!held) {
          state.leaseErrors.push({ reason: 'unknown_lease', payload });
          return { ok: false, code: 'lease_not_found', message: `No active lease ${String(leaseId)}` };
        }
        const clientId = payload.clientId ?? payload.client_id;
        const targetId = payload.targetId ?? payload.target_id;
        if (clientId !== held.clientId || targetId !== held.targetId) {
          state.leaseErrors.push({ reason: 'mismatch', payload, held });
          return { ok: false, code: 'lease_mismatch', message: 'Lease holder/domain mismatch' };
        }
        state.leases.delete(leaseId);
        return { ok: true, released: leaseId };
      };
    }
  }

  return driver;
}

async function createServiceForDriver(workDir, driver, extra = {}) {
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  return createCuaService({
    localDriver: driver,
    env: { KIKI_CUA_BUS_DIR: busDir, RUSTCUA_KIKI_BRIDGE_BIN: '' },
    dataDir: path.join(workDir, 'state'),
    ...extra,
  });
}

function makeMockBridgeScript({
  logPath,
  statePath = '',
  exitMarkerPath = '',
  releaseAllReject = false,
}) {
  return `import { appendFileSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

const logPath = ${JSON.stringify(logPath)};
const statePath = ${JSON.stringify(statePath)};
const exitMarkerPath = ${JSON.stringify(exitMarkerPath)};
const releaseAllReject = ${releaseAllReject ? 'true' : 'false'};
function log(entry) {
  appendFileSync(logPath, JSON.stringify(entry) + '\\n');
}
function send(obj) {
  process.stdout.write(JSON.stringify(obj) + '\\n');
}
let policy = { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 };
if (statePath && existsSync(statePath)) {
  try {
    policy = JSON.parse(readFileSync(statePath, 'utf8'));
  } catch (parseError) {
    log({ parseError: String(parseError && parseError.message ? parseError.message : parseError) });
  }
}
const capabilities = ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'windows_list', 'windows_focus'];
const sessionSnapshot = { session_id: 'mock-session', state: 'ready', generation_id: 4, execution_epoch: 9 };
send({
  jsonrpc: '2.0',
  method: 'ready',
  params: {
    backend: 'cua-kiki-bridge',
    version: '0.1.0',
    protocol: 'rust-cua-bridge-v1',
    humanPanelToken: 'panel-secret-token-0123456789',
    capabilities,
  },
});
const rl = createInterface({ input: process.stdin });
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  log({ method: msg.method, params: msg.params });
  const respond = (result) => send({ jsonrpc: '2.0', id: msg.id, result });
  const fail = (code, message) => send({ jsonrpc: '2.0', id: msg.id, error: { code: -32000, message, data: { code } } });
  if (msg.method === 'shutdown') {
    respond(true);
    process.exit(0);
    return;
  }
  switch (msg.method) {
    case 'ping':
      respond({ ok: true, backend: 'cua-kiki-bridge' });
      break;
    case 'status':
      respond({ ok: true, capabilities, coexistence: policy, session: sessionSnapshot });
      break;
    case 'setCoexistence':
      policy = {
        operation_mode: msg.params.operation_mode ?? policy.operation_mode,
        auto_yield: msg.params.auto_yield ?? policy.auto_yield,
        deadband_px: msg.params.deadband_px ?? policy.deadband_px,
      };
      if (statePath) writeFileSync(statePath, JSON.stringify(policy));
      respond({ ok: true, coexistence: policy });
      if (exitMarkerPath && !existsSync(exitMarkerPath)) {
        writeFileSync(exitMarkerPath, '1');
        setTimeout(() => process.exit(0), 10);
      }
      break;
    case 'releaseAll':
      if (releaseAllReject) fail('release_failed', 'release failed by mock bridge');
      else respond({ ok: true });
      break;
    case 'listMonitors':
      respond({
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
        cursor: { x: 10, y: 20 },
        selfElevated: false,
      });
      break;
    case 'getCursorPos':
      respond({ x: 10, y: 20 });
      break;
    case 'listWindows':
      respond({
        windows: [{
          hwnd: '0x100',
          windowId: '0x100',
          title: 'Mock Bridge Window',
          processName: 'mock',
          app: 'mock',
        }],
      });
      break;
    case 'focusWindow':
    case 'restoreWindow':
      respond({ hwnd: msg.params.hwnd, windowId: msg.params.hwnd, title: 'Mock Bridge Window', processName: 'mock', app: 'mock' });
      break;
    case 'capture':
      respond({
        imageBase64: Buffer.from('MOCK_PNG').toString('base64'),
        mimeType: 'image/png',
        imageSize: { width: 96, height: 54 },
        logicalSize: { width: 1920, height: 1080 },
        targetOrigin: { x: 0, y: 0 },
        cropBounds: null,
        cursor: { x: 10, y: 20 },
        foregroundWindow: null,
        accessibility: [],
      });
      break;
    case 'mouseMove':
      respond({ ok: true, blocked: false, cursor: { x: msg.params.screenX, y: msg.params.screenY } });
      break;
    case 'mouseClick':
    case 'mouseDown':
    case 'mouseUp':
    case 'mouseDrag':
    case 'mouseScroll':
      respond({
        ok: true,
        blocked: false,
        cursor: { x: msg.params.screenX ?? msg.params.endX ?? 0, y: msg.params.screenY ?? msg.params.endY ?? 0 },
      });
      break;
    case 'keyChord':
    case 'holdKey':
      respond({ ok: true, blocked: false });
      break;
    case 'typeText':
      respond({ ok: true, blocked: false, mode: msg.params.mode || 'auto', length: String(msg.params.text || '').length });
      break;
    case 'clipboardGet':
      respond({ text: 'mock-clip' });
      break;
    case 'clipboardSet':
      respond({ ok: true });
      break;
    case 'stop':
      respond({ ok: true, stopped: true });
      break;
    case 'resume':
      respond({ ok: true });
      break;
    default:
      respond({ ok: true });
      break;
  }
});
`;
}

async function readBridgeLog(logPath) {
  const raw = await readFile(logPath, 'utf8');
  return raw.split('\n').filter(Boolean).map((line) => JSON.parse(line));
}

test('W12-01: coexistence policy syncs to driver, reflects status readback, replays after restart, and surfaces failures', async () => {
  const workDir = await makeIsolatedTmpDir('w1201-coexist');
  const driver = createInstrumentedDriver({ withStatus: true });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const settings = { operationMode: 'background_strict', autoYield: true, takeoverThresholdPx: 77 };
    const state = await service.handlePanelRequest('state', {}, { settings });
    assert.equal(state.ok, true);
    assert.deepEqual(state.coexistence, {
      operationMode: 'background_strict',
      autoYield: true,
      takeoverThresholdPx: 77,
    });
    const setCalls = driver.state.calls.filter((c) => c.method === 'setCoexistence');
    assert.equal(setCalls.length, 1);
    assert.deepEqual(setCalls[0].args, {
      operationMode: 'background_strict',
      autoYield: true,
      takeoverThresholdPx: 77,
    });

    // Fast cached state request still goes through ensure + does not duplicate unchanged policy.
    const cached = await service.handlePanelRequest('state', { fast: true }, { settings });
    assert.equal(cached.ok, true);
    assert.equal(driver.count('setCoexistence'), 1);

    // Driver restart: true -> false -> true must trigger re-application.
    driver.setReady(false);
    await service.handlePanelRequest('state', { fast: true }, { settings });
    assert.equal(driver.count('setCoexistence'), 1);
    driver.setReady(true);
    await service.handlePanelRequest('state', { fast: true }, { settings });
    assert.ok(driver.count('setCoexistence') >= 2, 'setCoexistence must be re-applied after driver readiness recovery');

    // Policy change applies again.
    const changedSettings = { operationMode: 'foreground', autoYield: false, takeoverThresholdPx: 0 };
    const changed = await service.handlePanelRequest('state', {}, { settings: changedSettings });
    assert.equal(changed.ok, true);
    assert.deepEqual(changed.coexistence, changedSettings);
    assert.equal(driver.lastCall('setCoexistence').args.operationMode, 'foreground');

    // Status failure must surface as a readback failure instead of echoing desired settings.
    driver.state.behaviors.status = async () => {
      throw new Error('status unavailable');
    };
    const failedReadback = await service.handlePanelRequest('state', {}, { settings });
    assert.equal(failedReadback.ok, false);
    assert.equal(failedReadback.code, 'driver_status_failed');
    assert.equal(failedReadback.coexistence, null);
    assert.match(failedReadback.message, /status unavailable/);
    assert.equal(failedReadback.driverBackend, 'legacy');

    driver.state.behaviors.status = async () => ({ ok: false, code: 'status_down', message: 'status RPC rejected' });
    const rejectedReadback = await service.handlePanelRequest('state', {}, { settings });
    assert.equal(rejectedReadback.ok, false);
    assert.equal(rejectedReadback.code, 'driver_status_failed');
    assert.equal(rejectedReadback.coexistence, null);
    assert.match(rejectedReadback.message, /status RPC rejected/);
    delete driver.state.behaviors.status;

    // Download failure must surface instead of echoing requested settings.
    driver.state.behaviors.setCoexistence = async () => {
      throw Object.assign(new Error('coexistence rejected'), { code: 'coexistence_rejected' });
    };
    await assert.rejects(
      () => service.handlePanelRequest('state', {}, { settings: { operationMode: 'isolated' } }),
      (err) => err?.code === 'coexistence_rejected' || /coexistence rejected/.test(err?.message || ''),
    );
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-01: local lock and background_strict gates block writes while list/frame stay readable and panel identity stays scoped', async () => {
  const workDir = await makeIsolatedTmpDir('w1201-gates');
  const driver = createInstrumentedDriver({ withStatus: true });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const lockRes = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: true, reason: 'user lock' },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(lockRes.ok, true);
    assert.equal(lockRes.takeoverActive, true);

    // list stays readable while locked
    const listRes = await service.executeTool('cua_windows', { action: 'list' }, {});
    assert.ok(!listRes.isError, listRes.output);
    assert.equal(JSON.parse(listRes.output).count, 1);

    // frame stays readable, with preview flag forwarded to capture
    const frameRes = await service.handlePanelRequest('frame', { targetId: 'local:primary' }, {});
    assert.equal(frameRes.ok, true);
    assert.equal(driver.lastCall('capture').args.preview, true);

    // direct observe is not a preview and must send preview:false
    const observeRes = await service.executeTool('cua_observe', { targetId: 'local:primary' }, { imageIn: false });
    assert.ok(!observeRes.isError, observeRes.output);
    assert.equal(driver.lastCall('capture').args.preview, false);

    // window focus/restore and act are denied with zero local writes while locked
    for (const action of ['focus', 'restore']) {
      const res = await service.executeTool('cua_windows', { action, hwnd: '0x100' }, {});
      assert.equal(res.isError, true, res.output);
      assert.equal(JSON.parse(res.output).code, 'human_takeover_active');
    }
    assert.equal(driver.count('focusWindow'), 0);
    assert.equal(driver.count('restoreWindow'), 0);

    const lockedAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 100, y: 100 }],
      observeAfter: false,
    }, {});
    assert.equal(lockedAct.isError, true);
    assert.equal(JSON.parse(lockedAct.output).code, 'human_takeover_active');
    assert.equal(driver.count('mouseClick'), 0);

    // Trusted panel input passes fromHumanPanel:true after stopping the agent.
    const clickBeforeTrusted = driver.count('mouseClick');
    const trustedClick = await service.handlePanelRequest(
      'action',
      { targetId: 'local:primary', kind: 'click', normX: 500, normY: 500 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(trustedClick.ok, true);
    assert.equal(driver.count('mouseClick'), clickBeforeTrusted + 1);
    assert.equal(driver.lastCall('mouseClick').opts?.fromHumanPanel, true);

    // Untrusted/forged panel call must not bypass the lock or receive the panel flag.
    const untrusted = await service.handlePanelRequest(
      'action',
      { targetId: 'local:primary', kind: 'click', normX: 300, normY: 300, fromHumanPanel: true },
      {},
    );
    assert.equal(untrusted.ok, false);
    assert.equal(untrusted.code, 'human_takeover_active');
    assert.equal(driver.count('mouseClick'), clickBeforeTrusted + 1);
    assert.notEqual(driver.lastCall('mouseClick').opts?.fromHumanPanel, false);

    // Trusted release resumes the driver, then normal tools work without the panel flag.
    const releaseRes = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(releaseRes.ok, true);
    assert.equal(releaseRes.takeoverActive, false);
    assert.equal(driver.count('resume'), 1);

    const focusRes = await service.executeTool('cua_windows', { action: 'focus', hwnd: '0x100' }, {});
    assert.ok(!focusRes.isError, focusRes.output);
    assert.equal(driver.count('focusWindow'), 1);

    const normalAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 100, y: 100 }],
      observeAfter: false,
    }, {});
    assert.ok(!normalAct.isError, normalAct.output);
    assert.notEqual(driver.lastCall('mouseClick').opts?.fromHumanPanel, true);

    // background_strict denies window focus/restore and all non-wait local writes.
    const strictSettings = { operationMode: 'background_strict' };
    for (const action of ['focus', 'restore']) {
      const res = await service.executeTool('cua_windows', { action, hwnd: '0x100' }, { settings: strictSettings });
      assert.equal(res.isError, true, res.output);
      assert.equal(JSON.parse(res.output).code, 'background_strict_denied');
    }
    assert.equal(driver.count('focusWindow'), 1);
    assert.equal(driver.count('restoreWindow'), 0);

    const strictList = await service.executeTool('cua_windows', { action: 'list' }, { settings: strictSettings });
    assert.ok(!strictList.isError, strictList.output);

    const clicksBeforeStrict = driver.count('mouseClick');
    const strictAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 100, y: 100 }],
      observeAfter: false,
    }, { settings: strictSettings });
    assert.equal(strictAct.isError, true);
    const strictJson = JSON.parse(strictAct.output);
    assert.equal(strictJson.code, 'background_strict_denied');
    assert.equal(strictJson.executed, 0);
    assert.equal(driver.count('mouseClick'), clicksBeforeStrict);

    const waitOnly = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'wait', durationMs: 5 }],
      observeAfter: false,
    }, { settings: strictSettings });
    assert.ok(!waitOnly.isError, waitOnly.output);
    assert.equal(JSON.parse(waitOnly.output).executed, 1);
    assert.equal(driver.count('mouseClick'), clicksBeforeStrict);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-01/W12-02: rust-bridge protects humanPanelToken, scopes write auth, forwards preview, replays coexistence, and rejects releaseAll cleanup', async () => {
  const workDir = await makeIsolatedTmpDir('w1201-bridge');
  const logPath = path.join(workDir, 'bridge-log.jsonl');
  const statePath = path.join(workDir, 'bridge-state.json');
  const exitMarkerPath = path.join(workDir, 'exit-once.marker');
  const scriptPath = path.join(workDir, 'mock-bridge.mjs');
  const fakeBinary = path.join(workDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBinary, '', 'utf8');
  await writeFile(scriptPath, makeMockBridgeScript({ logPath, statePath, exitMarkerPath }), 'utf8');

  const spawnMockScript = (exe, args, opts) => spawn(process.execPath, [scriptPath], opts);
  const bridge = createRustBridge({
    binaryPath: fakeBinary,
    env: {},
    hostPlatform: process.platform,
    idleTimeoutMs: 0,
    spawnProcess: spawnMockScript,
  });
  try {
    await bridge.warmup();
    await bridge.status();
    const readyInfo = bridge.getReadyInfo();
    assert.ok(readyInfo);
    assert.equal('humanPanelToken' in readyInfo, false);
    assert.equal(JSON.stringify(readyInfo).includes('panel-secret-token'), false);
    assert.ok(Array.isArray(readyInfo.capabilities));
    assert.ok(readyInfo.capabilities.includes('windows_list'));

    // capture forwards preview unchanged
    await bridge.capture({ hwnd: '', preview: true, targetW: 100, targetH: 100 });
    await bridge.capture({ hwnd: '', preview: false, targetW: 100, targetH: 100 });

    // Every write method scopes humanPanelToken to opts.fromHumanPanel === true and
    // forwards finite expectedGenerationId / expectedExecutionEpoch fences.
    const expectedWriteOpts = { fromHumanPanel: true, expectedGenerationId: 7, expectedExecutionEpoch: 3 };
    await bridge.mouseMove(1, 2, {});
    await bridge.mouseMove(1, 2, { fromHumanPanel: true });
    await bridge.mouseMove(7, 8, { expectedGenerationId: 7, expectedExecutionEpoch: 3 });
    await bridge.mouseMove(9, 10, { expectedGenerationId: '7', expectedExecutionEpoch: Number.NaN });
    await bridge.mouseClick({ screenX: 3, screenY: 4 }, {});
    await bridge.mouseClick({ screenX: 3, screenY: 4 }, expectedWriteOpts);
    await bridge.mouseDown({ hasCoords: true, screenX: 5, screenY: 6 }, expectedWriteOpts);
    await bridge.mouseUp({ hasCoords: true, screenX: 5, screenY: 6 }, expectedWriteOpts);
    await bridge.mouseDrag({ startX: 1, startY: 2, endX: 3, endY: 4 }, expectedWriteOpts);
    await bridge.mouseScroll({ screenX: 1, screenY: 2, deltaY: 1 }, expectedWriteOpts);
    await bridge.keyChord('Ctrl+C', expectedWriteOpts);
    await bridge.holdKey('Shift', 5, expectedWriteOpts);
    await bridge.typeText({ text: 'hi' }, expectedWriteOpts);
    await bridge.focusWindow('0x100', expectedWriteOpts);
    await bridge.restoreWindow('0x100', expectedWriteOpts);
    await bridge.clipboardSet('secret', expectedWriteOpts);
    await bridge.resume();
    await bridge.resume({ fromHumanPanel: true });

    let entries = await readBridgeLog(logPath);
    const captures = entries.filter((e) => e.method === 'capture');
    assert.equal(captures[0].params.preview, true);
    assert.equal(captures[1].params.preview, false);
    const mouseMoves = entries.filter((e) => e.method === 'mouseMove');
    assert.equal('humanPanelToken' in mouseMoves[0].params, false);
    assert.equal('expectedGenerationId' in mouseMoves[0].params, false);
    assert.equal('expectedExecutionEpoch' in mouseMoves[0].params, false);
    assert.equal(mouseMoves[1].params.humanPanelToken, 'panel-secret-token-0123456789');
    assert.equal('expectedGenerationId' in mouseMoves[1].params, false);
    assert.equal('humanPanelToken' in mouseMoves[2].params, false);
    assert.equal(mouseMoves[2].params.expectedGenerationId, 7);
    assert.equal(mouseMoves[2].params.expectedExecutionEpoch, 3);
    assert.equal('expectedGenerationId' in mouseMoves[3].params, false);
    assert.equal('expectedExecutionEpoch' in mouseMoves[3].params, false);
    const clicks = entries.filter((e) => e.method === 'mouseClick');
    assert.equal('humanPanelToken' in clicks[0].params, false);
    assert.equal('expectedGenerationId' in clicks[0].params, false);
    assert.equal(clicks[1].params.humanPanelToken, 'panel-secret-token-0123456789');
    assert.equal(clicks[1].params.expectedGenerationId, 7);
    assert.equal(clicks[1].params.expectedExecutionEpoch, 3);
    for (const method of ['mouseDown', 'mouseUp', 'mouseDrag', 'mouseScroll', 'keyChord', 'holdKey', 'typeText', 'focusWindow', 'restoreWindow', 'clipboardSet']) {
      const logged = entries.filter((e) => e.method === method);
      assert.ok(logged.length >= 1, `missing ${method}`);
      assert.equal(logged.at(-1).params.humanPanelToken, 'panel-secret-token-0123456789', `${method} must include panel token only for trusted panel`);
      assert.equal(logged.at(-1).params.expectedGenerationId, 7, `${method} must forward expectedGenerationId`);
      assert.equal(logged.at(-1).params.expectedExecutionEpoch, 3, `${method} must forward expectedExecutionEpoch`);
    }
    const resumes = entries.filter((e) => e.method === 'resume');
    assert.equal(resumes.length, 2);
    assert.equal('humanPanelToken' in resumes[0].params, false);
    assert.equal(resumes[1].params.humanPanelToken, 'panel-secret-token-0123456789');

    // Coexistence policy replay after worker restart.
    await bridge.setCoexistence({ operationMode: 'background_strict', autoYield: true, takeoverThresholdPx: 77 });
    const deadline = Date.now() + 1_500;
    while (bridge.isReady() && Date.now() < deadline) {
      await sleep(10);
    }
    assert.equal(bridge.isReady(), false, 'mock bridge should exit once after first setCoexistence');
    const statusAfterRestart = await bridge.status();
    assert.equal(statusAfterRestart.coexistence.operation_mode, 'background_strict');
    assert.equal(statusAfterRestart.coexistence.auto_yield, true);
    assert.equal(statusAfterRestart.coexistence.deadband_px, 77);
    entries = await readBridgeLog(logPath);
    const setEntries = entries.filter((e) => e.method === 'setCoexistence');
    const statusEntries = entries.filter((e) => e.method === 'status');
    assert.ok(setEntries.length >= 2, 'replayed setCoexistence expected after restart');
    assert.deepEqual(setEntries[0].params, { operation_mode: 'background_strict', auto_yield: true, deadband_px: 77 });
    assert.ok(entries.lastIndexOf(setEntries.at(-1)) < entries.lastIndexOf(statusEntries.at(-1)), 'replay must complete before status');
  } finally {
    await bridge.dispose();
  }

  // releaseAllInputs must reject instead of resolving with {ok:false}.
  const rejectLog = path.join(workDir, 'reject-log.jsonl');
  const rejectScript = path.join(workDir, 'mock-bridge-reject.mjs');
  await writeFile(rejectScript, makeMockBridgeScript({ logPath: rejectLog, releaseAllReject: true }), 'utf8');
  const rejectBridge = createRustBridge({
    binaryPath: fakeBinary,
    env: {},
    hostPlatform: process.platform,
    idleTimeoutMs: 0,
    spawnProcess: (exe, args, opts) => spawn(process.execPath, [rejectScript], opts),
  });
  try {
    await rejectBridge.warmup();
    await assert.rejects(
      () => rejectBridge.releaseAllInputs(),
      (err) => err?.code === 'release_failed' || /release failed/.test(err?.message || ''),
    );
  } finally {
    await rejectBridge.dispose();
  }

  await rm(workDir, { recursive: true, force: true });
});

test('W12-01: service end-to-end with a real rust bridge sends panel token only for trusted panel writes and rejects untrusted locked writes', async () => {
  const workDir = await makeIsolatedTmpDir('w1201-e2e');
  const logPath = path.join(workDir, 'bridge-log.jsonl');
  const scriptPath = path.join(workDir, 'mock-bridge.mjs');
  await writeFile(scriptPath, makeMockBridgeScript({ logPath }), 'utf8');
  const fakeBinary = path.join(workDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBinary, '', 'utf8');
  const bridge = createRustBridge({
    binaryPath: fakeBinary,
    env: {},
    hostPlatform: process.platform,
    idleTimeoutMs: 0,
    spawnProcess: (exe, args, opts) => spawn(process.execPath, [scriptPath], opts),
  });
  const service = await createServiceForDriver(workDir, bridge);
  try {
    const trustedPanelClick = await service.handlePanelRequest(
      'action',
      { targetId: 'local:primary', kind: 'click', normX: 500, normY: 500 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(trustedPanelClick.ok, true, JSON.stringify(trustedPanelClick));
    let entries = await readBridgeLog(logPath);
    let clicks = entries.filter((e) => e.method === 'mouseClick');
    assert.equal(clicks.length, 1);
    assert.equal(clicks[0].params.humanPanelToken, 'panel-secret-token-0123456789');

    const lockedToolAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 100, y: 100 }],
      observeAfter: false,
    }, {});
    assert.equal(lockedToolAct.isError, true);
    assert.equal(JSON.parse(lockedToolAct.output).code, 'human_takeover_active');

    const untrustedPanel = await service.handlePanelRequest(
      'action',
      { targetId: 'local:primary', kind: 'click', normX: 100, normY: 100, fromHumanPanel: true },
      {},
    );
    assert.equal(untrustedPanel.ok, false);
    assert.equal(untrustedPanel.code, 'human_takeover_active');
    entries = await readBridgeLog(logPath);
    assert.equal(entries.filter((e) => e.method === 'mouseClick').length, 1);

    const released = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(released.ok, true);

    const normalAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 120, y: 120 }],
      observeAfter: false,
    }, {});
    assert.ok(!normalAct.isError, normalAct.output);
    entries = await readBridgeLog(logPath);
    clicks = entries.filter((e) => e.method === 'mouseClick');
    assert.equal(clicks.length, 2);
    assert.equal('humanPanelToken' in clicks[1].params, false);
    assert.equal(clicks[1].params.expectedGenerationId, 4);
    assert.equal(clicks[1].params.expectedExecutionEpoch, 9);

    const frameRes = await service.handlePanelRequest('frame', { targetId: 'local:primary' }, {});
    assert.equal(frameRes.ok, true);
    entries = await readBridgeLog(logPath);
    let captures = entries.filter((e) => e.method === 'capture');
    assert.equal(captures.at(-1).params.preview, true);

    const observeRes = await service.executeTool('cua_observe', { targetId: 'local:primary' }, { imageIn: false });
    assert.ok(!observeRes.isError, observeRes.output);
    entries = await readBridgeLog(logPath);
    captures = entries.filter((e) => e.method === 'capture');
    assert.equal(captures.at(-1).params.preview, false);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-02: local takeover locks immediately without slow discovery, orders stop before releaseAll, and reports cleanup failures honestly', async () => {
  const workDir = await makeIsolatedTmpDir('w1202-takeover');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  let providerTargetsCalls = 0;
  const provider = await createCuaProviderServer({
    providerId: 'slow-w1202-provider',
    busDir,
    handlers: {
      async listTargets() {
        providerTargetsCalls += 1;
        await sleep(1_500);
        return [];
      },
      async act() {
        return { ok: true, targetId: 'remote:slow', executed: 0, results: [] };
      },
    },
  });
  const driver = createInstrumentedDriver({ listMonitorsDelayMs: 1_500 });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const startedAt = Date.now();
    const lockRes = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: true, reason: 'instant lock' },
      {},
      { fromHumanPanel: true },
    );
    const elapsedMs = Date.now() - startedAt;
    assert.equal(lockRes.ok, true, JSON.stringify(lockRes));
    assert.ok(elapsedMs < 100, `local takeover should lock fast, took ${elapsedMs}ms`);
    assert.equal(driver.count('listMonitors'), 0);
    assert.equal(providerTargetsCalls, 0);
    const timeline = driver.state.events.filter((e) => e === 'stop' || e === 'releaseAllInputs');
    assert.deepEqual(timeline, ['stop', 'releaseAllInputs']);
    assert.equal(lockRes.takeoverActive, true);
    assert.equal(lockRes.controlledBy, 'human');
  } finally {
    await service.dispose();
    await provider.close();
  }

  // stop throws: must still attempt releaseAll and report stop failure.
  {
    const driverStopFail = createInstrumentedDriver({
      behaviors: {
        stop: async () => {
          throw Object.assign(new Error('stop failure'), { code: 'stop_boom' });
        },
      },
    });
    const serviceStopFail = await createServiceForDriver(path.join(workDir, 'stop-fail'), driverStopFail);
    try {
      const res = await serviceStopFail.handlePanelRequest(
        'takeover',
        { targetId: 'local:primary', active: true },
        {},
        { fromHumanPanel: true },
      );
      assert.equal(res.ok, false);
      const out = res;
      assert.equal(out.code, 'takeover_stop_failed');
      assert.equal(out.localLocked, true);
      assert.equal(out.stopOk, false);
      assert.equal(out.cleanupOk, true);
      assert.match(out.stopError, /stop failure/);
      assert.equal(driverStopFail.count('stop'), 1);
      assert.equal(driverStopFail.count('releaseAllInputs'), 1);
      assert.deepEqual(
        driverStopFail.state.events.filter((e) => e === 'stop' || e === 'releaseAllInputs'),
        ['stop', 'releaseAllInputs'],
      );
    } finally {
      await serviceStopFail.dispose();
    }
  }

  // releaseAllInputs returns ok:false / throws: must report cleanup failure.
  for (const [label, releaseBehavior] of [
    ['returns false', async () => ({ ok: false, error: 'release false failure' })],
    ['throws', async () => { throw new Error('release throw failure'); }],
  ]) {
    const driverCleanupFail = createInstrumentedDriver({
      behaviors: { releaseAllInputs: releaseBehavior },
    });
    const serviceCleanupFail = await createServiceForDriver(path.join(workDir, `cleanup-${label.replace(/\s+/g, '-')}`), driverCleanupFail);
    try {
      const res = await serviceCleanupFail.handlePanelRequest(
        'takeover',
        { targetId: 'local:primary', active: true },
        {},
        { fromHumanPanel: true },
      );
      assert.equal(res.ok, false);
      const out = res;
      assert.equal(out.code, 'takeover_cleanup_failed');
      assert.equal(out.localLocked, true);
      assert.equal(out.stopOk, true);
      assert.equal(out.cleanupOk, false);
      assert.ok(out.cleanupError && out.cleanupError.length > 0);
      assert.equal(driverCleanupFail.count('stop'), 1);
      assert.equal(driverCleanupFail.count('releaseAllInputs'), 1);
    } finally {
      await serviceCleanupFail.dispose();
    }
  }

  // Old mock without stop is tolerated, but missing releaseAllInputs fails.
  {
    const legacyMock = createInstrumentedDriver();
    delete legacyMock.stop;
    const serviceLegacy = await createServiceForDriver(path.join(workDir, 'no-stop'), legacyMock);
    try {
      const okRes = await serviceLegacy.handlePanelRequest('takeover', { targetId: 'local:primary', active: true }, {}, { fromHumanPanel: true });
      assert.equal(okRes.ok, true, JSON.stringify(okRes));
      assert.equal(legacyMock.count('releaseAllInputs'), 1);
    } finally {
      await serviceLegacy.dispose();
    }
    const noRelease = createInstrumentedDriver();
    delete noRelease.releaseAllInputs;
    const serviceNoRelease = await createServiceForDriver(path.join(workDir, 'no-release'), noRelease);
    try {
      const failRes = await serviceNoRelease.handlePanelRequest('takeover', { targetId: 'local:primary', active: true }, {}, { fromHumanPanel: true });
      assert.equal(failRes.ok, false);
      const out = failRes;
      assert.equal(out.code, 'takeover_cleanup_failed');
      assert.equal(out.cleanupOk, false);
      assert.equal(out.localLocked, true);
    } finally {
      await serviceNoRelease.dispose();
    }
  }

  // resume failure keeps takeover active and blocks writes until a successful handback.
  {
    const driverResume = createInstrumentedDriver({
      behaviors: {
        resume: async () => ({ ok: false, error: 'resume refused' }),
      },
    });
    const serviceResume = await createServiceForDriver(path.join(workDir, 'resume-fail'), driverResume);
    try {
      const lock = await serviceResume.handlePanelRequest('takeover', { targetId: 'local:primary', active: true }, {}, { fromHumanPanel: true });
      assert.equal(lock.ok, true);
      const failedRelease = await serviceResume.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {}, { fromHumanPanel: true });
      assert.equal(failedRelease.ok, false);
      const out = failedRelease;
      assert.equal(out.code, 'takeover_resume_failed');
      assert.equal(out.localLocked, true);
      assert.equal(out.takeoverActive, true);
      assert.equal(driverResume.count('resume'), 1);

      const blocked = await serviceResume.executeTool('cua_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 100, y: 100 }],
        observeAfter: false,
      }, {});
      assert.equal(blocked.isError, true);
      assert.equal(JSON.parse(blocked.output).code, 'human_takeover_active');
      assert.equal(driverResume.count('mouseClick'), 0);

      driverResume.state.behaviors.resume = async () => ({ ok: true });
      const released = await serviceResume.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {}, { fromHumanPanel: true });
      assert.equal(released.ok, true);
      assert.equal(released.takeoverActive, false);
      assert.equal(driverResume.count('resume'), 2);
      const allowed = await serviceResume.executeTool('cua_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 100, y: 100 }],
        observeAfter: false,
      }, {});
      assert.ok(!allowed.isError, allowed.output);
      assert.equal(driverResume.count('mouseClick'), 1);
    } finally {
      await serviceResume.dispose();
    }
  }

  await rm(workDir, { recursive: true, force: true });
});

test('W12-02: old writer cleanup failure aborts driver switch before instantiating the next driver', async () => {
  const workDir = await makeIsolatedTmpDir('w1202-switch');
  const fakeBinary = path.join(workDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBinary, '', 'utf8');

  const cases = [
    ['stop', async () => { throw new Error('old stop exploded'); }],
    ['releaseAllInputs', async () => ({ ok: false, error: 'old release rejected' })],
    ['dispose', async () => { throw new Error('old dispose exploded'); }],
  ];

  for (const [stage, failureBehavior] of cases) {
    let legacyFactoryCalls = 0;
    let rustFactoryCalls = 0;
    const legacyDriver = createInstrumentedDriver({
      noSetCoexistence: true,
      withLease: false,
      behaviors: { [stage]: failureBehavior },
    });
    const service = createCuaService({
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, `bus-${stage}`) },
      dataDir: path.join(workDir, `state-${stage}`),
      legacyDriverFactory: () => {
        legacyFactoryCalls += 1;
        return legacyDriver;
      },
      rustBridgeFactory: () => {
        rustFactoryCalls += 1;
        return createInstrumentedDriver();
      },
    });
    try {
      const settings = { localDriverBackend: 'legacy', bridgeBinaryPath: fakeBinary };
      await service.handlePanelRequest('state', {}, { settings });
      assert.equal(legacyFactoryCalls, 1);
      assert.equal(service.getLocalDriverBackend(), 'legacy');
      await assert.rejects(
        () => service.switchLocalDriver('rust-bridge'),
        (err) => {
          assert.equal(err?.code, 'local_driver_switch_failed');
          assert.equal(err?.stage, stage);
          assert.ok(Array.isArray(err?.errors) && err.errors.length >= 1);
          assert.equal(err.errors[0].stage, stage);
          assert.equal(err?.unsettledOldWriter, true);
          return true;
        },
      );
      assert.equal(rustFactoryCalls, 0, 'next driver factory must not be called when old writer cleanup fails');
      assert.equal(service.getLocalDriverBackend(), 'legacy');
      // Old driver remains selected and usable.
      const after = await service.handlePanelRequest('state', {}, { settings });
      assert.equal(after.ok, true);
      assert.equal(after.driverBackend, 'legacy');
      assert.equal(legacyFactoryCalls, 1);
      delete legacyDriver.state.behaviors[stage];
    } finally {
      delete legacyDriver.state.behaviors[stage];
      await service.dispose();
    }
  }

  await rm(workDir, { recursive: true, force: true });
});

test('W12-03: concurrent remote acts pair lease ids/client ids/domain precisely, old release never frees new lease, body unchanged, 409 preserved', async () => {
  const workDir = await makeIsolatedTmpDir('w1203-remote');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  const recordedBodies = [];
  let actCallIndex = 0;
  let actMode = 'delayed_ok';
  const provider = await createCuaProviderServer({
    providerId: 'kiki-w1203-remote',
    displayName: 'W1203 Remote',
    busDir,
    handlers: {
      async listTargets() {
        return [{
          id: 'remote:w1203',
          providerId: 'kiki-w1203-remote',
          kind: 'remote-desktop',
          label: 'Remote W1203',
          platform: 'desktop',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot', 'click', 'type', 'takeover'],
        }];
      },
      async act(body) {
        recordedBodies.push(JSON.parse(JSON.stringify(body)));
        actCallIndex += 1;
        const callNo = actCallIndex;
        if (actMode === 'lock') {
          return { ok: false, code: 'human_takeover_active', message: 'Provider locked', takeoverActive: true };
        }
        await sleep(callNo === 1 ? 160 : 25);
        return {
          ok: true,
          targetId: body.targetId,
          executed: body.actions.length,
          results: body.actions.map((a) => ({ kind: a.kind, ok: true })),
        };
      },
    },
  });
  const driver = createInstrumentedDriver();
  const service = await createServiceForDriver(workDir, driver);
  try {
    const settings = { operationMode: 'preferred', autoYield: false, takeoverThresholdPx: 0 };
    const actArgs = {
      targetId: 'remote:w1203',
      actions: [{ kind: 'click', x: 400, y: 300 }],
      observeAfter: false,
    };
    const [first, second] = await Promise.all([
      service.executeTool('cua_act', actArgs, { settings }),
      service.executeTool('cua_act', actArgs, { settings }),
    ]);
    assert.ok(!first.isError, first.output);
    assert.ok(!second.isError, second.output);
    assert.equal(driver.state.leaseErrors.length, 0, JSON.stringify(driver.state.leaseErrors));

    const acquires = driver.state.calls.filter((c) => c.method === 'acquireRemoteLease').map((c) => c.args);
    const releases = driver.state.calls.filter((c) => c.method === 'releaseRemoteLease').map((c) => c.args);
    assert.equal(acquires.length, 2);
    assert.equal(releases.length, 2);
    assert.equal(acquires[0].clientId, 'kiki-agent:1');
    assert.equal(acquires[1].clientId, 'kiki-agent:2');
    assert.equal(acquires[0].client_id, 'kiki-agent:1');
    assert.equal(acquires[1].client_id, 'kiki-agent:2');
    assert.equal(acquires[0].targetId, 'remote:w1203');
    assert.equal(acquires[1].targetId, 'remote:w1203');
    assert.equal(acquires[0].target_id, 'remote:w1203');
    assert.equal(acquires[1].target_id, 'remote:w1203');

    // Second request (shorter delay) settles first, then the first delayed settlement releases only its own lease.
    assert.deepEqual(releases.map((r) => r.leaseId).sort(), [1, 2]);
    assert.equal(releases[0].clientId, 'kiki-agent:2');
    assert.equal(releases[0].leaseId, 2);
    assert.equal(releases[1].clientId, 'kiki-agent:1');
    assert.equal(releases[1].leaseId, 1);
    for (const payload of releases) {
      assert.deepEqual(
        Object.keys(payload).sort(),
        ['clientId', 'client_id', 'leaseId', 'lease_id', 'targetId', 'target_id'],
      );
      assert.equal(payload.targetId, 'remote:w1203');
      assert.equal(payload.target_id, 'remote:w1203');
      assert.equal(payload.clientId, payload.client_id);
      assert.equal(payload.leaseId, payload.lease_id);
    }
    assert.equal(driver.state.leases.size, 0, 'all acquired leases should be released by their own request');

    // v1 request body stays untouched.
    for (const body of recordedBodies) {
      assert.deepEqual(Object.keys(body).sort(), ['actions', 'coordinateMode', 'overrideHumanTakeover', 'targetId']);
      assert.deepEqual(body.actions, [{ kind: 'click', x: 400, y: 300 }]);
      assert.equal(body.coordinateMode, 'normalized_1000');
      assert.equal(body.overrideHumanTakeover, false);
    }

    // 409 human_takeover_active passes through and still settles the lease.
    actMode = 'lock';
    const acquiresBefore = driver.state.calls.filter((c) => c.method === 'acquireRemoteLease').length;
    const releasesBefore = driver.state.calls.filter((c) => c.method === 'releaseRemoteLease').length;
    const lockedRes = await service.executeTool('cua_act', actArgs, { settings });
    assert.equal(lockedRes.isError, true, lockedRes.output);
    const lockedOut = JSON.parse(lockedRes.output);
    assert.equal(lockedOut.code, 'human_takeover_active');
    assert.equal(lockedOut.httpStatus, 409);
    assert.equal(lockedOut.takeoverActive, true);
    assert.equal(driver.state.calls.filter((c) => c.method === 'acquireRemoteLease').length, acquiresBefore + 1);
    assert.equal(driver.state.calls.filter((c) => c.method === 'releaseRemoteLease').length, releasesBefore + 1);
    assert.equal(driver.state.leases.size, 0);
    assert.equal(driver.state.leaseErrors.length, 0);
  } finally {
    await service.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-03: remote writes without paired lease methods are rejected before any /v1/act POST', async () => {
  const workDir = await makeIsolatedTmpDir('w1203-no-lease');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  let actPosts = 0;
  const provider = await createCuaProviderServer({
    providerId: 'kiki-w1203-nolease',
    displayName: 'No Lease Remote',
    busDir,
    handlers: {
      async listTargets() {
        return [{
          id: 'remote:nolease',
          providerId: 'kiki-w1203-nolease',
          kind: 'remote-desktop',
          label: 'No Lease Target',
          platform: 'desktop',
          online: true,
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot', 'click'],
        }];
      },
      async act(body) {
        actPosts += 1;
        return { ok: true, targetId: body.targetId, executed: body.actions.length, results: [] };
      },
    },
  });

  try {
    for (const [label, opts] of [
      ['none', { withLease: false }],
      ['acquire-only', { withLease: true, withReleaseLease: false }],
    ]) {
      const driver = createInstrumentedDriver(opts);
      const service = await createServiceForDriver(workDir, driver, { dataDir: path.join(workDir, `state-${label}`) });
      try {
        const res = await service.executeTool('cua_act', {
          targetId: 'remote:nolease',
          actions: [{ kind: 'click', x: 100, y: 100 }],
          observeAfter: false,
        }, { settings: {} });
        assert.equal(res.isError, true, res.output);
        const out = JSON.parse(res.output);
        assert.equal(out.ok, false);
        assert.equal(out.code, 'remote_lease_unsupported');
        assert.equal(out.authorizationDenied, true);
        assert.equal(out.remoteRequestSent, false);
        assert.equal(actPosts, 0, 'no /v1/act request may be sent without lease capability');
      } finally {
        await service.dispose();
      }
    }

    // Local actions do not require remote lease methods.
    const localDriver = createInstrumentedDriver({ withLease: false });
    const localService = await createServiceForDriver(workDir, localDriver, { dataDir: path.join(workDir, 'state-local-only') });
    try {
      const localRes = await localService.executeTool('cua_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 100, y: 100 }],
        observeAfter: false,
      }, {});
      assert.ok(!localRes.isError, localRes.output);
      assert.equal(localDriver.count('mouseClick'), 1);
    } finally {
      await localService.dispose();
    }
  } finally {
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-04: failed local batch steps stop immediately with exact executed prefix, outcome handling, and no fake cursor', async () => {
  const workDir = await makeIsolatedTmpDir('w1204-steps');
  const twoClicks = {
    targetId: 'local:primary',
    actions: [
      { kind: 'click', x: 100, y: 100 },
      { kind: 'click', x: 200, y: 200 },
    ],
    observeAfter: false,
  };

  try {
    // First step returns ok:false, blocked:false
    {
      const driver = createInstrumentedDriver({
        behaviors: {
          mouseClick: async () => ({ ok: false, blocked: false, code: 'denied_by_driver', message: 'first step rejected' }),
        },
      });
      const service = await createServiceForDriver(path.join(workDir, 'first-ok-false'), driver);
      try {
        const res = await service.executeTool('cua_act', twoClicks, {});
        assert.equal(res.isError, true);
        const out = JSON.parse(res.output);
        assert.equal(out.ok, false);
        assert.equal(out.code, 'denied_by_driver');
        assert.equal(out.executed, 0);
        assert.deepEqual(out.results, []);
        assert.equal(out.failedStepIndex, 0);
        assert.equal(out.failedAction, 'click');
        assert.equal(driver.count('mouseClick'), 1);
      } finally {
        await service.dispose();
      }
    }

    // Second step fails via outcome status failed -> first prefix retained; only 2 calls
    {
      let clickNo = 0;
      const driver = createInstrumentedDriver({
        behaviors: {
          mouseClick: async () => {
            clickNo += 1;
            if (clickNo === 2) {
              return { ok: true, blocked: false, outcome: { status: 'failed', code: 'post_failed', message: 'second failed' } };
            }
            return { blocked: false, cursor: { x: 960, y: 540 } };
          },
        },
      });
      const service = await createServiceForDriver(path.join(workDir, 'second-outcome'), driver);
      try {
        const res = await service.executeTool('cua_act', twoClicks, {});
        assert.equal(res.isError, true);
        const out = JSON.parse(res.output);
        assert.equal(out.ok, false);
        assert.equal(out.code, 'post_failed');
        assert.equal(out.executed, 1);
        assert.equal(out.results.length, 1);
        assert.equal(out.failedStepIndex, 1);
        assert.equal(out.failedAction, 'click');
        assert.equal(out.outcome.status, 'failed');
        assert.equal(driver.count('mouseClick'), 2);
      } finally {
        await service.dispose();
      }
    }

    // Driver throws on first call -> structured failure, no throw escape
    {
      const driver = createInstrumentedDriver({
        behaviors: {
          mouseClick: async () => {
            throw Object.assign(new Error('driver crashed'), { code: 'driver_crashed' });
          },
        },
      });
      const service = await createServiceForDriver(path.join(workDir, 'throw'), driver);
      try {
        const res = await service.executeTool('cua_act', twoClicks, {});
        assert.equal(res.isError, true);
        const out = JSON.parse(res.output);
        assert.equal(out.code, 'driver_crashed');
        assert.equal(out.executed, 0);
        assert.equal(out.results.length, 0);
        assert.equal(out.failedStepIndex, 0);
        assert.equal(driver.count('mouseClick'), 1);
      } finally {
        await service.dispose();
      }
    }

    // blocked:true / nack / unknown all stop before subsequent actions
    for (const [label, failureResult] of [
      ['blocked-true', { blocked: true, code: 'blocked_policy' }],
      ['nack-outcome', { ok: true, blocked: false, outcome: { status: 'nack' } }],
      ['unknown-outcome', { ok: true, blocked: false, outcome: { status: 'unknown' } }],
    ]) {
      const driver = createInstrumentedDriver({
        behaviors: {
          mouseClick: async () => failureResult,
        },
      });
      const service = await createServiceForDriver(workDir, driver, { dataDir: path.join(workDir, `state-${label}`) });
      try {
        const res = await service.executeTool('cua_act', twoClicks, {});
        assert.equal(res.isError, true, label);
        const out = JSON.parse(res.output);
        assert.equal(out.ok, false, label);
        assert.equal(out.executed, 0, label);
        assert.equal(out.results.length, 0, label);
        assert.equal(out.failedStepIndex, 0, label);
        assert.equal(driver.count('mouseClick'), 1, label);
      } finally {
        await service.dispose();
      }
    }

    // move failure must stop before click and must not write a fake lastSyntheticCursor
    {
      let moveCalls = 0;
      const driver = createInstrumentedDriver({
        behaviors: {
          mouseMove: async () => {
            moveCalls += 1;
            return { ok: false, blocked: false, code: 'move_failed', message: 'move denied', cursor: { x: 1900, y: 1000 } };
          },
        },
      });
      const service = await createServiceForDriver(path.join(workDir, 'move-fail'), driver);
      try {
        const moveRes = await service.executeTool('cua_act', {
          targetId: 'local:primary',
          actions: [
            { kind: 'move', x: 950, y: 950 },
            { kind: 'click', x: 100, y: 100 },
          ],
          observeAfter: false,
        }, {});
        assert.equal(moveRes.isError, true);
        const out = JSON.parse(moveRes.output);
        assert.equal(out.ok, false);
        assert.equal(out.code, 'move_failed');
        assert.equal(out.executed, 0);
        assert.equal(out.results.length, 0);
        assert.equal(out.failedStepIndex, 0);
        assert.equal(out.failedAction, 'move');
        assert.equal(moveCalls, 1);
        assert.equal(driver.count('mouseClick'), 0);

        // If a fake cursor were recorded far from physical cursor (200,200), auto-yield would trip.
        const nextRes = await service.executeTool('cua_act', {
          targetId: 'local:primary',
          actions: [{ kind: 'click', x: 100, y: 100 }],
          observeAfter: false,
        }, { settings: { autoYield: true, takeoverThresholdPx: 1 } });
        assert.ok(!nextRes.isError, `lastSyntheticCursor must not be fabricated on failure: ${nextRes.output}`);
        assert.equal(driver.count('mouseClick'), 1);
      } finally {
        await service.dispose();
      }
    }

    // clipboard_get failure is also checked and stops the batch
    {
      const driver = createInstrumentedDriver({
        behaviors: {
          clipboardGet: async () => ({ ok: false, code: 'clipboard_denied', message: 'clipboard unavailable' }),
        },
      });
      const service = await createServiceForDriver(path.join(workDir, 'clip-fail'), driver);
      try {
        const res = await service.executeTool('cua_act', {
          targetId: 'local:primary',
          actions: [
            { kind: 'clipboard_get' },
            { kind: 'click', x: 100, y: 100 },
          ],
          observeAfter: false,
        }, {});
        assert.equal(res.isError, true);
        const out = JSON.parse(res.output);
        assert.equal(out.code, 'clipboard_denied');
        assert.equal(out.executed, 0);
        assert.equal(out.results.length, 0);
        assert.equal(driver.count('mouseClick'), 0);
      } finally {
        await service.dispose();
      }
    }
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-06: capabilities are truthfully disclosed per driver and unsupported som/window capture fail explicitly', async () => {
  const workDir = await makeIsolatedTmpDir('w1206-caps');
  const fakeBinary = path.join(workDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBinary, '', 'utf8');
  const rustCaps = ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'windows_list', 'windows_focus'];
  const rustSettings = { localDriverBackend: 'rust-bridge', bridgeBinaryPath: fakeBinary };

  // Explicit rust-bridge capabilities
  {
    let rustFactoryCalls = 0;
    const rustWindow = { hwnd: '0x100', windowId: '0x100', title: 'Rust Mock Window', processName: 'mock', app: 'mock' };
    const rustDriver = createInstrumentedDriver({
      backend: 'rust-bridge',
      readyCapabilities: rustCaps,
      behaviors: {
        listWindows: async () => ({ windows: [rustWindow] }),
        focusWindow: async () => ({ ...rustWindow }),
      },
    });
    const service = createCuaService({
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-rust') },
      dataDir: path.join(workDir, 'state-rust'),
      legacyDriverFactory: () => createInstrumentedDriver(),
      rustBridgeFactory: () => {
        rustFactoryCalls += 1;
        return rustDriver;
      },
    });
    try {
      const targetsRes = await service.executeTool('cua_targets', { action: 'list' }, { settings: rustSettings });
      assert.ok(!targetsRes.isError, targetsRes.output);
      const inventory = JSON.parse(targetsRes.output);
      const display = inventory.targets.find((t) => t.id === 'local:primary');
      assert.ok(display);
      assert.equal(display.capabilities.includes('som'), false);
      assert.equal(display.capabilities.includes('clipboard'), false);
      assert.ok(display.capabilities.includes('windows_list'));
      assert.equal(rustFactoryCalls, 1);

      // Pin a geometry-less window in real rust-bridge wire shape and verify truthful disclosure.
      const focusRes = await service.executeTool('cua_windows', { action: 'focus', hwnd: '0x100', pinTarget: true }, { settings: rustSettings });
      assert.ok(!focusRes.isError, focusRes.output);
      const pinnedId = JSON.parse(focusRes.output).pinnedTargetId;
      assert.ok(pinnedId);
      const targetsWithWindow = JSON.parse((await service.executeTool('cua_targets', { action: 'list' }, { settings: rustSettings })).output);
      const windowTarget = targetsWithWindow.targets.find((t) => t.id === pinnedId);
      assert.ok(windowTarget);
      assert.equal(windowTarget.bounds, null);
      assert.equal(windowTarget.dimensions, null);
      for (const cap of ['click', 'move', 'drag', 'scroll', 'type', 'key', 'screenshot', 'zoom', 'grid', 'som', 'clipboard']) {
        assert.equal(windowTarget.capabilities.includes(cap), false, `rust window target must not claim ${cap}`);
      }
      assert.ok(windowTarget.capabilities.includes('windows_focus'));
      const rustWindowAct = await service.executeTool('cua_act', {
        targetId: pinnedId,
        actions: [{ kind: 'click', x: 500, y: 500 }],
        observeAfter: false,
      }, { settings: rustSettings });
      assert.equal(rustWindowAct.isError, true, rustWindowAct.output);
      const rustWindowActOut = JSON.parse(rustWindowAct.output);
      assert.equal(rustWindowActOut.code, 'window_target_not_writable');
      assert.equal(rustWindowActOut.executed, 0);
      assert.equal(rustDriver.count('mouseClick'), 0);

      // Overlay som on rust display target is rejected without calling capture.
      const captureBefore = rustDriver.count('capture');
      const somObs = await service.executeTool('cua_observe', { targetId: 'local:primary', overlay: 'som' }, { settings: rustSettings, imageIn: false });
      assert.equal(somObs.isError, true, somObs.output);
      assert.equal(JSON.parse(somObs.output).code, 'unsupported_capability');
      assert.equal(rustDriver.count('capture'), captureBefore);

      // Window-scoped frame on rust window target is rejected explicitly.
      const frameRes = await service.handlePanelRequest('frame', { targetId: pinnedId }, { settings: rustSettings });
      assert.equal(frameRes.ok, false);
      assert.equal(frameRes.code, 'unsupported_capability');
      assert.equal(rustDriver.count('capture'), captureBefore);

      // Display frame still works and uses preview:true.
      const displayFrame = await service.handlePanelRequest('frame', { targetId: 'local:primary' }, { settings: rustSettings });
      assert.equal(displayFrame.ok, true, JSON.stringify(displayFrame));
      assert.equal(rustDriver.lastCall('capture').args.preview, true);
    } finally {
      await service.dispose();
    }
  }

  // Rust default when no explicit capabilities are available
  {
    const defaultRustDriver = createInstrumentedDriver({ backend: 'rust-bridge' });
    const service = createCuaService({
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-rust-default') },
      dataDir: path.join(workDir, 'state-rust-default'),
      rustBridgeFactory: () => defaultRustDriver,
    });
    try {
      const targetsRes = await service.executeTool('cua_targets', { action: 'list' }, { settings: rustSettings });
      const display = JSON.parse(targetsRes.output).targets.find((t) => t.id === 'local:primary');
      assert.deepEqual(display.capabilities, rustCaps);
    } finally {
      await service.dispose();
    }
  }

  // Legacy capabilities stay unchanged (including som, clipboard, windows; window screenshot preserved).
  {
    const legacyDriver = createInstrumentedDriver();
    const service = await createServiceForDriver(path.join(workDir, 'legacy'), legacyDriver);
    try {
      const targetsRes = await service.executeTool('cua_targets', { action: 'list' }, {});
      const inventory = JSON.parse(targetsRes.output);
      const display = inventory.targets.find((t) => t.id === 'local:primary');
      assert.deepEqual(display.capabilities, [
        'screenshot', 'zoom', 'grid', 'som', 'click', 'move', 'drag', 'scroll', 'type', 'key',
        'clipboard', 'takeover', 'windows',
      ]);
      await service.executeTool('cua_windows', { action: 'focus', hwnd: '0x100', pinTarget: true }, {});
      const after = JSON.parse((await service.executeTool('cua_targets', { action: 'list' }, {})).output);
      const windowTarget = after.targets.find((t) => t.kind === 'local-window');
      assert.ok(windowTarget);
      assert.ok(windowTarget.capabilities.includes('screenshot'));
      assert.ok(windowTarget.capabilities.includes('som'));
      assert.ok(windowTarget.capabilities.includes('clipboard'));
    } finally {
      await service.dispose();
    }
  }

  await rm(workDir, { recursive: true, force: true });
});

test('W12-07: legacy grounding settings are removed from schema/normalize and never trigger external HTTP requests', async () => {
  assert.equal(Object.prototype.hasOwnProperty.call(CUA_SETTINGS_SCHEMA.schema.properties, 'groundingEndpoint'), false);
  assert.equal(Object.prototype.hasOwnProperty.call(CUA_SETTINGS_SCHEMA.schema.properties, 'groundingModel'), false);
  const actionDef = definitions.find((d) => d.name === 'cua_act');
  const labelDescription = actionDef.parameters.properties.actions.items.properties.label.description;
  assert.equal(/groundingEndpoint|groundingModel/i.test(labelDescription), false);

  const normalized = normalizeCuaSettings({
    groundingEndpoint: 'http://127.0.0.1:9/v1',
    groundingModel: 'vlm-x',
    operationMode: 'background_strict',
    autoYield: true,
    takeoverThresholdPx: 77,
  });
  assert.equal(Object.prototype.hasOwnProperty.call(normalized, 'groundingEndpoint'), false);
  assert.equal(Object.prototype.hasOwnProperty.call(normalized, 'groundingModel'), false);

  const workDir = await makeIsolatedTmpDir('w1207-grounding');
  let httpRequests = 0;
  const countServer = http.createServer(async (req, res) => {
    httpRequests += 1;
    for await (const _chunk of req) {
      void _chunk;
    }
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ choices: [{ message: { content: '{"x": 500, "y": 500}' } }] }));
  });
  await new Promise((resolve) => countServer.listen(0, '127.0.0.1', resolve));
  const port = countServer.address().port;
  const driver = createInstrumentedDriver();
  const service = await createServiceForDriver(workDir, driver);
  try {
    const res = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [
        { kind: 'click', x: 100, y: 100, label: 'Save' },
        { kind: 'click', x: 200, y: 200, label: 'Submit button' },
      ],
      observeAfter: false,
    }, {
      settings: {
        groundingEndpoint: `http://127.0.0.1:${port}/v1`,
        groundingModel: 'vlm-x',
      },
    });
    assert.ok(!res.isError, res.output);
    await sleep(30);
    assert.equal(httpRequests, 0, 'removed grounding settings must produce zero external HTTP requests');
    assert.equal(driver.count('mouseClick'), 2);
  } finally {
    await service.dispose();
    await new Promise((resolve) => countServer.close(resolve));
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-01: out-of-band core termination locks panel state, blocks agent unlock without resume, and only trusted panel resumes', async () => {
  const workDir = await makeIsolatedTmpDir('w1201-core-stop');
  let coreState = 'ready';
  let generation = 4;
  let executionEpoch = 2;
  const driver = createInstrumentedDriver({
    withStatus: true,
    behaviors: {
      status: async () => ({
        ok: true,
        session: { session_id: 'core-1', state: coreState, generation_id: generation, execution_epoch: executionEpoch },
        coexistence: { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 },
      }),
      stop: async () => {
        coreState = 'terminated';
        generation += 1;
        executionEpoch += 1;
        return { ok: true, stopped: true };
      },
      resume: async () => {
        coreState = 'ready';
        generation += 1;
        executionEpoch += 1;
        return { ok: true };
      },
    },
  });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const initial = await service.handlePanelRequest('state', {}, {});
    assert.equal(initial.ok, true, JSON.stringify(initial));
    assert.equal(initial.takeoverActive, false);
    assert.equal(initial.sessionState, 'ready');

    // Simulate an out-of-band core stop (physical Alt+T or external stop()).
    coreState = 'terminated';
    generation = 5;
    executionEpoch = 3;
    const stopped = await service.handlePanelRequest('state', {}, {});
    assert.equal(stopped.ok, true, JSON.stringify(stopped));
    assert.equal(stopped.takeoverActive, true);
    assert.equal(stopped.controlledBy, 'human');
    assert.equal(stopped.takeoverReason, 'Core session stopped');
    assert.equal(stopped.sessionState, 'terminated');
    const primaryView = stopped.targets.find((t) => t.id === 'local:primary');
    assert.ok(primaryView);
    assert.equal(primaryView.takeoverActive, true);
    assert.equal(primaryView.controlledBy, 'human');

    const deniedUnlock = await service.executeTool('cua_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: false,
    }, {});
    assert.equal(deniedUnlock.isError, true, deniedUnlock.output);
    const deniedOut = JSON.parse(deniedUnlock.output);
    assert.equal(deniedOut.ok, false);
    assert.equal(deniedOut.code, 'human_takeover_active');
    assert.equal(driver.count('resume'), 0);

    const deniedAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(deniedAct.isError, true, deniedAct.output);
    assert.equal(JSON.parse(deniedAct.output).code, 'human_takeover_active');
    assert.equal(driver.count('mouseClick'), 0);

    // Only the verified panel gesture may call resume, and it must mark the request.
    const released = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(released.ok, true, JSON.stringify(released));
    assert.equal(released.takeoverActive, false);
    assert.equal(released.controlledBy, 'agent');
    assert.equal(driver.count('resume'), 1);
    assert.equal(driver.lastCall('resume').opts?.fromHumanPanel, true);

    const recovered = await service.handlePanelRequest('state', {}, {});
    assert.equal(recovered.ok, true, JSON.stringify(recovered));
    assert.equal(recovered.takeoverActive, false);
    assert.equal(recovered.controlledBy, 'agent');
    assert.equal(recovered.sessionState, 'ready');

    const normalAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 100, y: 100 }],
      observeAfter: false,
    }, {});
    assert.ok(!normalAct.isError, normalAct.output);
    assert.equal(driver.count('mouseClick'), 1);
  } finally {
    await service.dispose();
  }

  // Even before any panel state poll, an agent unlock must check core status and reject.
  {
    const statusOnlyDriver = createInstrumentedDriver({
      withStatus: true,
      behaviors: {
        status: async () => ({
          ok: true,
          session: { session_id: 'core-2', state: 'paused', generation_id: 9, execution_epoch: 6 },
          coexistence: { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 },
        }),
      },
    });
    const statusOnlyService = await createServiceForDriver(path.join(workDir, 'status-only'), statusOnlyDriver);
    try {
      const denied = await statusOnlyService.executeTool('cua_targets', {
        action: 'takeover',
        targetId: 'local:primary',
        takeoverActive: false,
      }, {});
      assert.equal(denied.isError, true, denied.output);
      assert.equal(JSON.parse(denied.output).code, 'human_takeover_active');
      assert.equal(statusOnlyDriver.count('resume'), 0);
      const stateRes = await statusOnlyService.handlePanelRequest('state', {}, {});
      assert.equal(stateRes.takeoverActive, true);
      assert.equal(stateRes.controlledBy, 'human');
      assert.equal(stateRes.sessionState, 'paused');
    } finally {
      await statusOnlyService.dispose();
    }
  }

  await rm(workDir, { recursive: true, force: true });
});

test('W12-02: takeover and handback permanently supersede an in-flight local batch and write opts carry expected generation epoch', async () => {
  const workDir = await makeIsolatedTmpDir('w1202-batch-supersede');
  let coreState = 'ready';
  let generation = 11;
  let executionEpoch = 5;
  const driver = createInstrumentedDriver({
    withStatus: true,
    behaviors: {
      status: async () => ({
        ok: true,
        session: { session_id: 'core-batch', state: coreState, generation_id: generation, execution_epoch: executionEpoch },
        coexistence: { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 },
      }),
      stop: async () => {
        coreState = 'terminated';
        generation += 1;
        executionEpoch += 1;
        return { ok: true, stopped: true };
      },
      resume: async () => {
        coreState = 'ready';
        generation += 1;
        executionEpoch += 1;
        return { ok: true };
      },
    },
  });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const batchPromise = service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [
        { kind: 'wait', durationMs: 400 },
        { kind: 'click', x: 500, y: 500 },
      ],
      observeAfter: false,
    }, {});
    const deadline = Date.now() + 500;
    while (driver.count('status') < 1 && Date.now() < deadline) {
      await sleep(5);
    }
    await sleep(30);
    const locked = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: true, reason: 'mid-batch takeover' },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(locked.ok, true, JSON.stringify(locked));
    await sleep(50);
    const released = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(released.ok, true, JSON.stringify(released));
    assert.equal(released.takeoverActive, false);

    const batchRes = await batchPromise;
    assert.equal(batchRes.isError, true, batchRes.output);
    const batchOut = JSON.parse(batchRes.output);
    assert.equal(batchOut.ok, false);
    assert.equal(batchOut.code, 'batch_superseded_by_takeover');
    assert.equal(batchOut.executed, 0);
    assert.deepEqual(batchOut.results, []);
    assert.equal(driver.count('mouseClick'), 0);

    // A brand new batch after handback succeeds and fences each write with the current session.
    const nextAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 200, y: 200 }],
      observeAfter: false,
    }, {});
    assert.ok(!nextAct.isError, nextAct.output);
    assert.equal(driver.count('mouseClick'), 1);
    const lastClick = driver.lastCall('mouseClick');
    assert.equal(lastClick.opts.expectedGenerationId, generation);
    assert.equal(lastClick.opts.expectedExecutionEpoch, executionEpoch);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-02: unconfirmed stop or releaseAll cleanup blocks panel human action with zero driver writes', async () => {
  const workDir = await makeIsolatedTmpDir('w1202-cleanup-unconfirmed');
  const cases = [
    ['stop-and-release-fail', {
      stop: async () => { throw new Error('stop exploded'); },
      releaseAllInputs: async () => ({ ok: false, error: 'release failed' }),
    }, 'takeover_stop_failed'],
    ['release-false', {
      releaseAllInputs: async () => ({ ok: false, error: 'release failed' }),
    }, 'takeover_cleanup_failed'],
  ];

  for (const [label, behaviors, expectedFailureCode] of cases) {
    const driver = createInstrumentedDriver({ behaviors });
    const service = await createServiceForDriver(path.join(workDir, label), driver);
    try {
      const failedLock = await service.handlePanelRequest(
        'takeover',
        { targetId: 'local:primary', active: true, reason: 'user lock' },
        {},
        { fromHumanPanel: true },
      );
      assert.equal(failedLock.ok, false, JSON.stringify(failedLock));
      assert.equal(failedLock.code, expectedFailureCode);
      assert.equal(failedLock.localLocked, true);
      const stopsBefore = driver.count('stop');
      const releasesBefore = driver.count('releaseAllInputs');
      const clicksBefore = driver.count('mouseClick');

      const panelAction = await service.handlePanelRequest(
        'action',
        { targetId: 'local:primary', kind: 'click', normX: 500, normY: 500 },
        {},
        { fromHumanPanel: true },
      );
      assert.equal(panelAction.ok, false, JSON.stringify(panelAction));
      assert.equal(panelAction.code, 'takeover_cleanup_unconfirmed');
      assert.equal(panelAction.localLocked, true);
      assert.equal(panelAction.cleanupConfirmed, false);
      assert.equal(panelAction.targetId, 'local:primary');
      assert.equal(panelAction.takeoverActive, true);
      assert.equal(panelAction.controlledBy, 'human');
      assert.equal(driver.count('stop'), stopsBefore);
      assert.equal(driver.count('releaseAllInputs'), releasesBefore);
      assert.equal(driver.count('mouseClick'), clicksBefore);
    } finally {
      await service.dispose();
    }
  }

  // A direct panel action whose pre-action takeover cleanup fails must also report unconfirmed cleanup.
  {
    const directDriver = createInstrumentedDriver({
      behaviors: { releaseAllInputs: async () => ({ ok: false, error: 'release failed' }) },
    });
    const directService = await createServiceForDriver(path.join(workDir, 'direct-fail'), directDriver);
    try {
      const directAction = await directService.handlePanelRequest(
        'action',
        { targetId: 'local:primary', kind: 'click', normX: 500, normY: 500 },
        {},
        { fromHumanPanel: true },
      );
      assert.equal(directAction.ok, false, JSON.stringify(directAction));
      assert.equal(directAction.code, 'takeover_cleanup_unconfirmed');
      assert.equal(directAction.localLocked, true);
      assert.equal(directAction.cleanupConfirmed, false);
      assert.equal(directAction.takeoverActive, true);
      assert.equal(directAction.controlledBy, 'human');
      assert.equal(directDriver.count('mouseClick'), 0);
    } finally {
      await directService.dispose();
    }
  }

  await rm(workDir, { recursive: true, force: true });
});

test('W12-06: absent or geometry-less windows are never given fake bounds and are rejected before driver writes', async () => {
  const workDir = await makeIsolatedTmpDir('w1206-window-writable');
  try {
    // (a) Nonexistent local:window:0x0 must fail and never create a fake pinned window or click at (640,400).
    {
      const driver = createInstrumentedDriver({
        behaviors: {
          listWindows: async () => ({
            windows: [{ hwnd: '0x100', windowId: '0x100', title: 'Existing Window', processName: 'mock', app: 'mock' }],
          }),
        },
      });
      const service = await createServiceForDriver(path.join(workDir, 'absent-window'), driver);
      try {
        const actRes = await service.executeTool('cua_act', {
          targetId: 'local:window:0x0',
          coordinateMode: 'normalized_1000',
          actions: [{ kind: 'click', x: 500, y: 500 }],
          observeAfter: false,
        }, {});
        assert.equal(actRes.isError, true, actRes.output);
        const out = JSON.parse(actRes.output);
        assert.equal(out.ok, false);
        assert.equal(driver.count('mouseClick'), 0);
        assert.equal(driver.count('mouseMove'), 0);
        const targetsRes = await service.executeTool('cua_targets', { action: 'list' }, {});
        const inventory = JSON.parse(targetsRes.output);
        assert.equal(inventory.targets.some((t) => t.id === 'local:window:0x0'), false);
      } finally {
        await service.dispose();
      }
    }

    // (b) Existing window without bounds in real rust-bridge wire shape.
    {
      const fakeBinary = path.join(workDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
      await writeFile(fakeBinary, '', 'utf8');
      const rustCaps = ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'windows_list', 'windows_focus'];
      const rustSettings = { localDriverBackend: 'rust-bridge', bridgeBinaryPath: fakeBinary };
      const rustWindow = { hwnd: '0x200', windowId: '0x200', title: 'No Bounds Window', processName: 'no-bounds', app: 'no-bounds' };
      const rustDriver = createInstrumentedDriver({
        backend: 'rust-bridge',
        readyCapabilities: rustCaps,
        behaviors: {
          listWindows: async () => ({ windows: [rustWindow] }),
          focusWindow: async () => ({ ...rustWindow }),
        },
      });
      const service = createCuaService({
        env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-rust-window') },
        dataDir: path.join(workDir, 'state-rust-window'),
        rustBridgeFactory: () => rustDriver,
      });
      try {
        const focusRes = await service.executeTool('cua_windows', {
          action: 'focus',
          hwnd: '0x200',
          pinTarget: true,
        }, { settings: rustSettings });
        assert.ok(!focusRes.isError, focusRes.output);
        const pinnedId = JSON.parse(focusRes.output).pinnedTargetId;
        assert.equal(pinnedId, 'local:window:0x200');
        assert.equal(rustDriver.lastCall('focusWindow').args.hwnd, '0x200');

        const targetsRes = await service.executeTool('cua_targets', { action: 'list' }, { settings: rustSettings });
        assert.ok(!targetsRes.isError, targetsRes.output);
        const inventory = JSON.parse(targetsRes.output);
        const windowTarget = inventory.targets.find((t) => t.id === pinnedId);
        assert.ok(windowTarget);
        assert.equal(windowTarget.kind, 'local-window');
        assert.equal(windowTarget.bounds, null);
        assert.equal(windowTarget.dimensions, null);
        for (const cap of ['click', 'move', 'drag', 'scroll', 'type', 'key', 'screenshot', 'zoom', 'grid', 'som', 'clipboard']) {
          assert.equal(windowTarget.capabilities.includes(cap), false, `geometry-less rust window must not claim ${cap}`);
        }
        assert.ok(windowTarget.capabilities.includes('windows_focus'));

        const writesBefore = rustDriver.count('mouseClick') + rustDriver.count('mouseMove');
        const actRes = await service.executeTool('cua_act', {
          targetId: pinnedId,
          coordinateMode: 'normalized_1000',
          actions: [{ kind: 'click', x: 500, y: 500 }],
          observeAfter: false,
        }, { settings: rustSettings });
        assert.equal(actRes.isError, true, actRes.output);
        const actOut = JSON.parse(actRes.output);
        assert.equal(actOut.ok, false);
        assert.equal(actOut.code, 'window_target_not_writable');
        assert.equal(actOut.executed, 0);
        assert.equal(actOut.targetId, pinnedId);
        assert.equal(rustDriver.count('mouseClick') + rustDriver.count('mouseMove'), writesBefore);

        const panelAction = await service.handlePanelRequest(
          'action',
          { targetId: pinnedId, kind: 'click', normX: 500, normY: 500 },
          { settings: rustSettings },
          { fromHumanPanel: true },
        );
        assert.equal(panelAction.ok, false, JSON.stringify(panelAction));
        assert.equal(panelAction.code, 'window_target_not_writable');
        assert.equal(panelAction.executed, 0);
        assert.equal(rustDriver.count('mouseClick') + rustDriver.count('mouseMove'), writesBefore);
      } finally {
        await service.dispose();
      }
    }
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-02: entry status binds the pre-discovery core session and handback supersedes a batch blocked in discovery', async () => {
  const workDir = await makeIsolatedTmpDir('w1202-discovery-supersede');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  let targetRequestEnteredResolve = null;
  const targetRequestEntered = new Promise((resolve) => { targetRequestEnteredResolve = resolve; });
  let releaseTargets = null;
  const targetGate = new Promise((resolve) => { releaseTargets = resolve; });
  let coreState = 'ready';
  let generation = 1;
  let executionEpoch = 1;
  const driver = createInstrumentedDriver({
    withStatus: true,
    behaviors: {
      status: async () => ({
        ok: true,
        session: { session_id: 'core-discovery', state: coreState, generation_id: generation, execution_epoch: executionEpoch },
        coexistence: { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 },
      }),
      stop: async () => {
        coreState = 'terminated';
        generation += 1;
        executionEpoch += 1;
        return { ok: true, stopped: true };
      },
      resume: async () => {
        coreState = 'ready';
        generation += 1;
        executionEpoch += 1;
        return { ok: true };
      },
    },
  });
  const provider = await createCuaProviderServer({
    providerId: 'kiki-w1202-discovery',
    displayName: 'Slow Discovery Provider',
    busDir,
    handlers: {
      async listTargets() {
        targetRequestEnteredResolve?.();
        await targetGate;
        return [];
      },
      async act() {
        return { ok: true, executed: 0, results: [] };
      },
    },
  });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const batchPromise = service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [
        { kind: 'wait', durationMs: 25 },
        { kind: 'hold_key', key: 'a', durationMs: 25 },
      ],
      observeAfter: false,
    }, {});
    await targetRequestEntered;
    assert.ok(driver.count('status') >= 1, 'entry status must be sampled before remote target discovery');

    // Out-of-band stop while discovery is blocked, then trusted panel handback without any state refresh.
    coreState = 'terminated';
    generation += 1;
    executionEpoch += 1;
    const handback = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(handback.ok, true, JSON.stringify(handback));
    releaseTargets();

    const batchRes = await batchPromise;
    assert.equal(batchRes.isError, true, batchRes.output);
    const batchOut = JSON.parse(batchRes.output);
    assert.equal(batchOut.ok, false);
    assert.equal(batchOut.code, 'batch_superseded_by_takeover');
    assert.equal(batchOut.executed, 0);
    assert.deepEqual(batchOut.results, []);
    assert.equal(driver.count('mouseClick'), 0);
    assert.equal(driver.count('holdKey'), 0);
    assert.equal(driver.count('keyChord'), 0);
  } finally {
    releaseTargets?.();
    await service.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-02: a completed click prefix is preserved when takeover and handback supersede the following wait', async () => {
  const workDir = await makeIsolatedTmpDir('w1202-prefix-supersede');
  let coreState = 'ready';
  let generation = 7;
  let executionEpoch = 3;
  const driver = createInstrumentedDriver({
    withStatus: true,
    behaviors: {
      status: async () => ({
        ok: true,
        session: { session_id: 'core-prefix', state: coreState, generation_id: generation, execution_epoch: executionEpoch },
        coexistence: { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 },
      }),
      stop: async () => {
        coreState = 'terminated';
        generation += 1;
        executionEpoch += 1;
        return { ok: true, stopped: true };
      },
      resume: async () => {
        coreState = 'ready';
        generation += 1;
        executionEpoch += 1;
        return { ok: true };
      },
    },
  });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const batchPromise = service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [
        { kind: 'click', x: 100, y: 100 },
        { kind: 'wait', durationMs: 900 },
        { kind: 'click', x: 200, y: 200 },
      ],
      observeAfter: false,
    }, {});
    const clickDeadline = Date.now() + 1_000;
    while (driver.count('mouseClick') < 1 && Date.now() < clickDeadline) {
      await sleep(5);
    }
    assert.equal(driver.count('mouseClick'), 1);
    await sleep(50);
    const locked = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: true, reason: 'mid-batch takeover' },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(locked.ok, true, JSON.stringify(locked));
    const released = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(released.ok, true, JSON.stringify(released));

    const batchRes = await batchPromise;
    assert.equal(batchRes.isError, true, batchRes.output);
    const batchOut = JSON.parse(batchRes.output);
    assert.equal(batchOut.ok, false);
    assert.equal(batchOut.code, 'batch_superseded_by_takeover');
    assert.equal(batchOut.executed, 1);
    assert.equal(batchOut.results.length, 1);
    assert.equal(batchOut.results[0].kind, 'click');
    assert.equal(driver.count('mouseClick'), 1, 'the second click after handback must not execute');
  } finally {
    await service.dispose();
  }
});

test('W12-02: cleanup in flight blocks panel human action and failed cleanup requires an explicit retryCleanup handback', async () => {
  const workDir = await makeIsolatedTmpDir('w1202-cleanup-retry');
  let releaseAllShouldFail = true;
  const driver = createInstrumentedDriver({
    behaviors: {
      releaseAllInputs: async () => {
        await sleep(300);
        if (releaseAllShouldFail) return { ok: false, error: 'release blocked' };
        return { ok: true };
      },
    },
  });
  delete driver.resume;
  const service = await createServiceForDriver(workDir, driver);
  try {
    const lockPromise = service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: true, reason: 'user lock' },
      {},
      { fromHumanPanel: true },
    );
    await sleep(50);
    const earlyClick = await service.handlePanelRequest(
      'action',
      { targetId: 'local:primary', kind: 'click', normX: 500, normY: 500 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(earlyClick.ok, false, JSON.stringify(earlyClick));
    assert.equal(earlyClick.code, 'takeover_cleanup_unconfirmed');
    assert.equal(earlyClick.localLocked, true);
    assert.equal(earlyClick.cleanupConfirmed, false);
    assert.equal(earlyClick.targetId, 'local:primary');
    assert.equal(earlyClick.takeoverActive, true);
    assert.equal(earlyClick.controlledBy, 'human');
    assert.equal(driver.count('mouseClick'), 0);

    const lockRes = await lockPromise;
    assert.equal(lockRes.ok, false, JSON.stringify(lockRes));
    assert.equal(lockRes.code, 'takeover_cleanup_failed');
    assert.equal(lockRes.localLocked, true);
    assert.equal(driver.count('releaseAllInputs'), 1);

    const deniedHandback = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(deniedHandback.ok, false, JSON.stringify(deniedHandback));
    assert.equal(deniedHandback.code, 'takeover_cleanup_unconfirmed');
    assert.equal(deniedHandback.localLocked, true);
    assert.equal(deniedHandback.cleanupConfirmed, false);
    assert.equal(deniedHandback.targetId, 'local:primary');
    assert.equal(driver.count('releaseAllInputs'), 1);

    const blockedAct = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(blockedAct.isError, true, blockedAct.output);
    const blockedOut = JSON.parse(blockedAct.output);
    assert.equal(blockedOut.ok, false);
    assert.equal(blockedOut.code, 'takeover_cleanup_unconfirmed');
    assert.equal(blockedOut.executed, 0);
    assert.deepEqual(blockedOut.results, []);
    assert.equal(driver.count('mouseClick'), 0);

    releaseAllShouldFail = false;
    const retried = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false, retryCleanup: true },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(retried.ok, true, JSON.stringify(retried));
    assert.equal(retried.takeoverActive, false);
    assert.equal(retried.controlledBy, 'agent');
    assert.equal(driver.count('releaseAllInputs'), 2);

    const agentClick = await service.executeTool('cua_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.ok(!agentClick.isError, agentClick.output);
    assert.equal(driver.count('mouseClick'), 1);

    const panelClick = await service.handlePanelRequest(
      'action',
      { targetId: 'local:primary', kind: 'click', normX: 500, normY: 500 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(panelClick.ok, true, JSON.stringify(panelClick));
    assert.equal(driver.count('mouseClick'), 2);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-03: local cancellation leaves the remote lease held until the provider handler returns; same domain is blocked, other domains proceed', async () => {
  const workDir = await makeIsolatedTmpDir('w1203-cancel-lease');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  const targetA = 'remote:w1203a';
  const targetB = 'remote:w1203b';
  const counts = { [targetA]: 0, [targetB]: 0 };
  const inFlight = { [targetA]: 0, [targetB]: 0 };
  const maxInFlight = { [targetA]: 0, [targetB]: 0 };
  let firstAEnteredResolve = null;
  const firstAEntered = new Promise((resolve) => { firstAEnteredResolve = resolve; });
  const provider = await createCuaProviderServer({
    providerId: 'kiki-w1203-cancel',
    displayName: 'W1203 Cancel Provider',
    busDir,
    handlers: {
      async listTargets() {
        return [targetA, targetB].map((id) => ({
          id,
          providerId: 'kiki-w1203-cancel',
          kind: 'remote-desktop',
          label: id,
          platform: 'desktop',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot', 'click', 'takeover'],
        }));
      },
      async act(body) {
        const id = body.targetId;
        counts[id] += 1;
        inFlight[id] += 1;
        maxInFlight[id] = Math.max(maxInFlight[id], inFlight[id]);
        const callNo = counts[id];
        if (id === targetA && callNo === 1) {
          firstAEnteredResolve?.();
          await sleep(500);
        } else if (id === targetB) {
          await sleep(30);
        }
        inFlight[id] -= 1;
        return { ok: true, targetId: id, executed: 1, results: [{ kind: 'click', ok: true }] };
      },
    },
  });

  const activeByTarget = new Map();
  const leases = new Map();
  let leaseSeq = 0;
  let lastAcquire = null;
  const driver = createInstrumentedDriver({
    behaviors: {
      acquireRemoteLease: async (request = {}) => {
        lastAcquire = request;
        const targetKey = request.targetId ?? request.target_id;
        if (activeByTarget.has(targetKey)) {
          return { ok: false, code: 'domain_busy', message: 'Another action is still in flight for this domain.' };
        }
        leaseSeq += 1;
        const lease = {
          lease_id: leaseSeq,
          holder: { owner: 'mcp', client: request.clientId || request.client_id },
          target_id: targetKey,
          ttl_ms: request.ttlMs ?? request.ttl_ms ?? 30_000,
        };
        activeByTarget.set(targetKey, lease.lease_id);
        leases.set(lease.lease_id, {
          clientId: request.clientId,
          client_id: request.client_id,
          targetId: targetKey,
          target_id: targetKey,
        });
        return { ok: true, lease };
      },
      releaseRemoteLease: async (payload = {}) => {
        const leaseId = payload.leaseId ?? payload.lease_id;
        const held = leases.get(leaseId);
        if (!held) return { ok: false, code: 'lease_not_found', message: 'lease not found' };
        if (payload.clientId !== held.clientId || payload.targetId !== held.targetId) {
          return { ok: false, code: 'lease_mismatch', message: 'lease mismatch' };
        }
        leases.delete(leaseId);
        if (activeByTarget.get(held.targetId) === leaseId) activeByTarget.delete(held.targetId);
        return { ok: true, released: leaseId };
      },
    },
  });
  const service = await createServiceForDriver(workDir, driver);
  try {
    const abortA = new AbortController();
    const promiseA = service.executeTool('cua_act', {
      targetId: targetA,
      actions: [{ kind: 'click', x: 400, y: 300 }],
      observeAfter: false,
    }, { settings: {}, signal: abortA.signal });
    await firstAEntered;
    assert.equal(leases.size, 1);
    const clickBudget = computeRemoteActTimeoutBudgetMs({ actions: [{ kind: 'click', x: 400, y: 300 }] });
    assert.equal(clickBudget.leaseTtlMs, 46_000);
    assert.equal(lastAcquire?.ttlMs, clickBudget.leaseTtlMs);
    assert.equal(lastAcquire?.ttl_ms, clickBudget.leaseTtlMs);

    const abortAt = Date.now();
    abortA.abort();
    const resA = await promiseA;
    const cancelElapsed = Date.now() - abortAt;
    assert.equal(resA.isError, true, resA.output);
    const outA = JSON.parse(resA.output);
    assert.equal(outA.ok, false);
    assert.equal(outA.code, 'remote_action_cancelled_pending');
    assert.equal(outA.remoteRequestSent, true);
    assert.equal(outA.remoteOutcomePending, true);
    assert.equal(outA.domainLockHeldUntilSettled, true);
    assert.ok(cancelElapsed < 300, `cancelled request should report back immediately, took ${cancelElapsed}ms`);
    assert.equal(leases.size, 1, 'lease must remain held after local cancellation while the handler is still running');
    assert.equal(counts[targetA], 1);

    // Same-domain retry must be denied before POST while the first handler is still active.
    const resB = await service.executeTool('cua_act', {
      targetId: targetA,
      actions: [{ kind: 'click', x: 410, y: 300 }],
      observeAfter: false,
    }, { settings: {} });
    assert.equal(resB.isError, true, resB.output);
    const outB = JSON.parse(resB.output);
    assert.equal(outB.ok, false);
    assert.equal(outB.code, 'domain_busy');
    assert.equal(outB.authorizationDenied, true);
    assert.equal(outB.remoteRequestSent, false);
    assert.equal(counts[targetA], 1);
    assert.equal(leases.size, 1);

    // A different target domain can run concurrently while target A is pending.
    const resC = await service.executeTool('cua_act', {
      targetId: targetB,
      actions: [{ kind: 'click', x: 300, y: 300 }],
      observeAfter: false,
    }, { settings: {} });
    assert.ok(!resC.isError, resC.output);
    const outC = JSON.parse(resC.output);
    assert.equal(outC.ok, true);
    assert.equal(outC.targetId, targetB);
    assert.equal(counts[targetB], 1);
    assert.equal(counts[targetA], 1);
    assert.equal(leases.size, 1, 'only the still-pending target A lease should remain');
    assert.equal(activeByTarget.has(targetA), true);
    assert.equal(activeByTarget.has(targetB), false);

    const releaseDeadline = Date.now() + 2_000;
    while (leases.size > 0 && Date.now() < releaseDeadline) {
      await sleep(20);
    }
    assert.equal(leases.size, 0, 'lease must release only after the remote handler exits');
    assert.equal(activeByTarget.size, 0);
    assert.equal(maxInFlight[targetA], 1);
    assert.equal(counts[targetA], 1);

    // After the first handler settles and releases, the same-domain retry succeeds.
    const resB2 = await service.executeTool('cua_act', {
      targetId: targetA,
      actions: [{ kind: 'click', x: 500, y: 300 }],
      observeAfter: false,
    }, { settings: {} });
    assert.ok(!resB2.isError, resB2.output);
    const outB2 = JSON.parse(resB2.output);
    assert.equal(outB2.ok, true);
    assert.equal(counts[targetA], 2);
    assert.equal(maxInFlight[targetA], 1);
    assert.equal(leases.size, 0);
  } finally {
    await service.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-06: pinned windows require live enumeration, persisted dead selections fall back, and preview streams reject non-capturable targets before scheduling capture', async () => {
  const workDir = await makeIsolatedTmpDir('w1206-live-window');
  try {
    // (a) A selected live window that disappears is rejected before any local write.
    {
      let liveWindows = [{
        hwnd: '0x300',
        windowId: '0x300',
        title: 'Live Window',
        processName: 'mock',
        bounds: { x: 10, y: 20, width: 400, height: 300 },
        dpi: 96,
        scaleFactor: 1,
      }];
      const driver = createInstrumentedDriver({
        behaviors: {
          listWindows: async () => ({
            windows: liveWindows.map((win) => ({ ...win, bounds: { ...win.bounds } })),
          }),
        },
      });
      const service = await createServiceForDriver(path.join(workDir, 'live-window'), driver);
      try {
        const selectRes = await service.executeTool('cua_targets', {
          action: 'select',
          targetId: 'local:window:0x300',
        }, {});
        assert.ok(!selectRes.isError, selectRes.output);
        const selectOut = JSON.parse(selectRes.output);
        assert.equal(selectOut.selectedTargetId, 'local:window:0x300');
        assert.equal(selectOut.target.bounds.width, 400);

        liveWindows = [];
        const listWindowsBefore = driver.count('listWindows');
        const actRes = await service.executeTool('cua_act', {
          targetId: 'local:window:0x300',
          actions: [{ kind: 'click', x: 500, y: 500 }],
          observeAfter: false,
        }, {});
        assert.equal(actRes.isError, true, actRes.output);
        const actOut = JSON.parse(actRes.output);
        assert.equal(actOut.ok, false);
        assert.equal(actOut.code, 'target_not_found');
        assert.equal(actOut.executed, 0);
        assert.ok(driver.count('listWindows') > listWindowsBefore, 'every window use must enumerate live windows');
        assert.equal(driver.count('mouseClick'), 0);
        assert.equal(driver.count('mouseMove'), 0);

        const panelRes = await service.handlePanelRequest(
          'action',
          { targetId: 'local:window:0x300', kind: 'click', normX: 500, normY: 500 },
          {},
          { fromHumanPanel: true },
        );
        assert.equal(panelRes.ok, false, JSON.stringify(panelRes));
        assert.equal(panelRes.code, 'target_not_found');
        assert.equal(panelRes.executed, 0);
        assert.equal(driver.count('mouseClick'), 0);

        const listRes = await service.executeTool('cua_targets', { action: 'list' }, {});
        const inventory = JSON.parse(listRes.output);
        assert.equal(inventory.targets.some((t) => t.id === 'local:window:0x300' && t.online === true), false);
      } finally {
        await service.dispose();
      }
    }

    // (b) Restoring a dead persisted window selection must not recreate an online target on repeated state polls.
    {
      const stateDir = path.join(workDir, 'persisted-state');
      const busDir = path.join(workDir, 'persisted-bus');
      await mkdir(stateDir, { recursive: true });
      await mkdir(busDir, { recursive: true });
      await writeFile(
        path.join(stateDir, 'selected-target.json'),
        JSON.stringify({ selectedTargetId: 'local:window:0x0' }) + '\n',
        'utf8',
      );
      const driver = createInstrumentedDriver({
        behaviors: {
          listWindows: async () => ({ windows: [] }),
        },
      });
      const service = createCuaService({
        localDriver: driver,
        env: { KIKI_CUA_BUS_DIR: busDir, RUSTCUA_KIKI_BRIDGE_BIN: '' },
        dataDir: stateDir,
      });
      try {
        for (let i = 0; i < 2; i += 1) {
          const state = await service.handlePanelRequest('state', {}, {});
          assert.equal(state.ok, true, JSON.stringify(state));
          assert.equal(state.selectedTargetId, 'local:primary');
          assert.equal(state.targets.some((t) => t.id === 'local:window:0x0'), false);
          assert.equal(state.targets.some((t) => t.id === 'local:window:0x0' && t.online === true), false);
        }
      } finally {
        await service.dispose();
      }
    }

    // (c) openPanelStream rejects targets without screenshot support before scheduling any capture.
    {
      const driver = createInstrumentedDriver({ readyCapabilities: ['click', 'move'] });
      const service = await createServiceForDriver(path.join(workDir, 'no-screenshot'), driver);
      const session = {
        signal: new AbortController().signal,
        bufferedAmount: () => 0,
        sendBinary() {},
        sendText() {},
      };
      try {
        await assert.rejects(
          () => service.openPanelStream('screen', { targetId: 'local:primary' }, session, {}),
          (err) => {
            assert.equal(err instanceof TypeError, false);
            assert.equal(err.code, 'unsupported_capability');
            assert.equal(err.targetId, 'local:primary');
            return true;
          },
        );
        assert.equal(driver.count('capture'), 0);
      } finally {
        await service.dispose();
      }
    }

    // (d) openPanelStream rejects geometry-less targets (even with screenshot capability) before scheduling capture.
    {
      const driver = createInstrumentedDriver({
        monitors: [{
          index: 0,
          id: 'local:monitor-0',
          deviceName: 'DISPLAY1',
          primary: true,
          bounds: { x: 0, y: 0, width: 0, height: 0 },
          workArea: { x: 0, y: 0, width: 0, height: 0 },
          dpiX: 96,
          dpiY: 96,
          scaleFactor: 1,
        }],
      });
      const service = await createServiceForDriver(path.join(workDir, 'no-dimensions'), driver);
      const session = {
        signal: new AbortController().signal,
        bufferedAmount: () => 0,
        sendBinary() {},
        sendText() {},
      };
      try {
        await assert.rejects(
          () => service.openPanelStream('screen', { targetId: 'local:primary' }, session, {}),
          (err) => {
            assert.equal(err instanceof TypeError, false);
            assert.equal(err.code, 'stream_target_unavailable');
            assert.equal(err.targetId, 'local:primary');
            return true;
          },
        );
        assert.equal(driver.count('capture'), 0);
      } finally {
        await service.dispose();
      }
    }
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});


test('W12-06 R2: implicit act on a destroyed selected window rejects as target_not_found with zero writes and never falls back to primary', async () => {
  const workDir = await makeIsolatedTmpDir('w1206-r2-destroyed-implicit');
  try {
    const makeServiceWithWindow = async (subdir) => {
      let liveWindows = [{
        hwnd: '0xBEEF',
        windowId: '0xBEEF',
        title: 'Destroyed Later Window',
        processName: 'mock',
        bounds: { x: 10, y: 20, width: 640, height: 360 },
        dpi: 96,
        scaleFactor: 1,
      }];
      const driver = createInstrumentedDriver({
        behaviors: {
          listWindows: async () => ({
            windows: liveWindows.map((win) => ({ ...win, bounds: { ...win.bounds } })),
          }),
        },
      });
      const service = await createServiceForDriver(path.join(workDir, subdir), driver);
      const selectRes = await service.executeTool('cua_targets', {
        action: 'select',
        targetId: 'local:window:0xBEEF',
      }, {});
      assert.ok(!selectRes.isError, selectRes.output);
      assert.equal(JSON.parse(selectRes.output).selectedTargetId, 'local:window:0xBEEF');
      liveWindows = [];
      return { driver, service };
    };

    {
      const { driver, service } = await makeServiceWithWindow('agent');
      try {
        const actRes = await service.executeTool('cua_act', {
          actions: [{ kind: 'click', x: 500, y: 500 }],
          observeAfter: false,
        }, {});
        assert.equal(actRes.isError, true, actRes.output);
        const out = JSON.parse(actRes.output);
        assert.equal(out.ok, false);
        assert.equal(out.code, 'target_not_found');
        assert.equal(out.targetId, 'local:window:0xBEEF');
        assert.equal(out.executed, 0);
        assert.equal(out.results.length, 0);
        assert.equal(driver.count('mouseClick'), 0);
        assert.equal(driver.count('mouseMove'), 0);
        assert.equal(driver.count('mouseDown'), 0);
        const state = await service.handlePanelRequest('state', {}, {});
        assert.equal(state.ok, true, JSON.stringify(state));
        assert.equal(state.selectedTargetId, 'local:primary');
        assert.equal(state.targets.some((t) => t.id === 'local:window:0xBEEF'), false);
        assert.equal(driver.count('mouseClick'), 0);
      } finally {
        await service.dispose();
      }
    }

    {
      const { driver, service } = await makeServiceWithWindow('panel');
      try {
        const panelRes = await service.handlePanelRequest(
          'action',
          { kind: 'click', normX: 500, normY: 500 },
          {},
          { fromHumanPanel: true },
        );
        assert.equal(panelRes.isError, true, JSON.stringify(panelRes));
        assert.equal(panelRes.ok, false);
        assert.equal(panelRes.code, 'target_not_found');
        assert.equal(panelRes.targetId, 'local:window:0xBEEF');
        assert.equal(panelRes.executed, 0);
        assert.equal(driver.count('mouseClick'), 0);
        assert.equal(driver.count('mouseMove'), 0);
      } finally {
        await service.dispose();
      }
    }
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-06 R2: window enumeration failures reject implicit act as window_enumeration_failed with zero writes and preserve selection on list', async () => {
  const workDir = await makeIsolatedTmpDir('w1206-r2-enum-failure');
  try {
    let enumerationMode = 'ok';
    const liveWindows = [{
      hwnd: '0xBEEF',
      windowId: '0xBEEF',
      title: 'Enumeration Window',
      processName: 'mock',
      bounds: { x: 10, y: 20, width: 640, height: 360 },
      dpi: 96,
      scaleFactor: 1,
    }];
    const driver = createInstrumentedDriver({
      behaviors: {
        listWindows: async () => {
          if (enumerationMode === 'throw') {
            const err = new Error('Win32 EnumWindows failed with code 5');
            err.code = 'enum_windows_failed';
            throw err;
          }
          return { windows: liveWindows.map((win) => ({ ...win, bounds: { ...win.bounds } })) };
        },
      },
    });
    const service = await createServiceForDriver(path.join(workDir, 'state'), driver);
    try {
      const selectRes = await service.executeTool('cua_targets', {
        action: 'select',
        targetId: 'local:window:0xBEEF',
      }, {});
      assert.ok(!selectRes.isError, selectRes.output);
      assert.equal(JSON.parse(selectRes.output).selectedTargetId, 'local:window:0xBEEF');

      enumerationMode = 'throw';
      const listRes = await service.executeTool('cua_targets', { action: 'list' }, {});
      assert.ok(!listRes.isError, listRes.output);
      const inventory = JSON.parse(listRes.output);
      assert.equal(inventory.selectedTargetId, 'local:window:0xBEEF');
      assert.equal(inventory.targets.some((t) => t.id === 'local:window:0xBEEF'), true);

      const listCallsBeforeAct = driver.count('listWindows');
      const actRes = await service.executeTool('cua_act', {
        actions: [{ kind: 'click', x: 500, y: 500 }],
        observeAfter: false,
      }, {});
      assert.equal(actRes.isError, true, actRes.output);
      const out = JSON.parse(actRes.output);
      assert.equal(out.ok, false);
      assert.equal(out.code, 'window_enumeration_failed');
      assert.equal(out.targetId, 'local:window:0xBEEF');
      assert.equal(out.executed, 0);
      assert.equal(out.results.length, 0);
      assert.ok(driver.count('listWindows') > listCallsBeforeAct);
      assert.equal(driver.count('mouseClick'), 0);
      assert.equal(driver.count('mouseMove'), 0);
      assert.equal(driver.count('mouseDown'), 0);

      const panelRes = await service.handlePanelRequest(
        'action',
        { kind: 'click', normX: 500, normY: 500 },
        {},
        { fromHumanPanel: true },
      );
      assert.equal(panelRes.ok, false, JSON.stringify(panelRes));
      assert.equal(panelRes.code, 'window_enumeration_failed');
      assert.equal(panelRes.targetId, 'local:window:0xBEEF');
      assert.equal(panelRes.executed, 0);
      assert.equal(driver.count('mouseClick'), 0);

      const listAfterRes = await service.executeTool('cua_targets', { action: 'list' }, {});
      assert.ok(!listAfterRes.isError, listAfterRes.output);
      const inventoryAfter = JSON.parse(listAfterRes.output);
      assert.equal(inventoryAfter.selectedTargetId, 'local:window:0xBEEF');
    } finally {
      await service.dispose();
    }
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('W12-03 R2: remote act timeout and lease budgets scale with declared long batches and honor explicit test overrides', () => {
  const longBatch = {
    actions: [
      { kind: 'wait', durationMs: 9_000 },
      { kind: 'wait', durationMs: 9_000 },
      { kind: 'wait', durationMs: 9_000 },
      { kind: 'wait', durationMs: 9_000 },
      { kind: 'click', x: 700, y: 400 },
    ],
  };
  const longBudget = computeRemoteActTimeoutBudgetMs(longBatch);
  assert.deepEqual(longBudget, {
    batchWaitMs: 41_000,
    transportTimeoutMs: 71_000,
    leaseTtlMs: 86_000,
  });
  assert.ok(longBudget.transportTimeoutMs >= 66_000);
  assert.ok(longBudget.leaseTtlMs >= 81_000);

  const maxBatch = {
    actions: Array.from({ length: 16 }, () => ({ kind: 'wait', durationMs: 10_000 })),
  };
  const maxBudget = computeRemoteActTimeoutBudgetMs(maxBatch);
  assert.deepEqual(maxBudget, {
    batchWaitMs: 176_000,
    transportTimeoutMs: 206_000,
    leaseTtlMs: 221_000,
  });
  assert.ok(maxBudget.transportTimeoutMs >= 190_000);
  assert.ok(maxBudget.leaseTtlMs >= 205_000);

  const singleClick = computeRemoteActTimeoutBudgetMs({ actions: [{ kind: 'click', x: 1, y: 2 }] });
  assert.deepEqual(singleClick, {
    batchWaitMs: 1_000,
    transportTimeoutMs: 31_000,
    leaseTtlMs: 46_000,
  });

  const defaultDurations = computeRemoteActTimeoutBudgetMs({
    actions: [{ kind: 'wait' }, { kind: 'hold_key' }, { kind: 'drag' }],
  });
  assert.deepEqual(defaultDurations, {
    batchWaitMs: 3_890,
    transportTimeoutMs: 33_890,
    leaseTtlMs: 48_890,
  });

  const clampedDurations = computeRemoteActTimeoutBudgetMs({
    actions: [
      { kind: 'wait', durationMs: -5 },
      { kind: 'hold_key', durationMs: 25_000 },
      { kind: 'drag', durationMs: 0 },
    ],
  });
  assert.deepEqual(clampedDurations, {
    batchWaitMs: 13_000,
    transportTimeoutMs: 43_000,
    leaseTtlMs: 58_000,
  });

  const overridden = computeRemoteActTimeoutBudgetMs(longBatch, { timeoutMs: 180, leaseTtlMs: 1_100 });
  assert.deepEqual(overridden, {
    batchWaitMs: 41_000,
    transportTimeoutMs: 180,
    leaseTtlMs: 1_100,
  });
});

test('W12-03 R2: transport timeout keeps the remote lease held until fallback lease expiry; same-domain peak stays 1', async () => {
  const workDir = await makeIsolatedTmpDir('w1203-r2-timeout-pending');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  const targetA = 'remote:w1203-r2-a';
  const targetB = 'remote:w1203-r2-b';
  const counts = { [targetA]: 0, [targetB]: 0 };
  const inFlight = { [targetA]: 0, [targetB]: 0 };
  const maxInFlight = { [targetA]: 0, [targetB]: 0 };
  let firstAEnteredAt = 0;
  let firstAEnteredResolve = null;
  const firstAEntered = new Promise((resolve) => { firstAEnteredResolve = resolve; });
  const provider = await createCuaProviderServer({
    providerId: 'kiki-w1203-r2-timeout',
    displayName: 'W1203 R2 Timeout Provider',
    busDir,
    handlers: {
      async listTargets() {
        return [targetA, targetB].map((id) => ({
          id,
          providerId: 'kiki-w1203-r2-timeout',
          kind: 'remote-desktop',
          label: id,
          platform: 'desktop',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot', 'click', 'takeover'],
        }));
      },
      async act(body) {
        const id = body.targetId;
        counts[id] += 1;
        inFlight[id] += 1;
        maxInFlight[id] = Math.max(maxInFlight[id], inFlight[id]);
        const callNo = counts[id];
        if (id === targetA && callNo === 1) {
          firstAEnteredAt = Date.now();
          firstAEnteredResolve?.();
          await sleep(850);
        } else {
          await sleep(20);
        }
        inFlight[id] -= 1;
        return { ok: true, targetId: id, executed: 1, results: [{ kind: 'click', ok: true }] };
      },
    },
  });

  const activeByTarget = new Map();
  const leases = new Map();
  const acquireLog = [];
  const releaseLog = [];
  let leaseSeq = 0;
  const driver = createInstrumentedDriver({
    behaviors: {
      acquireRemoteLease: async (request = {}) => {
        const targetKey = request.targetId ?? request.target_id;
        if (activeByTarget.has(targetKey)) {
          return { ok: false, code: 'domain_busy', message: 'Another action is still in flight for this domain.' };
        }
        leaseSeq += 1;
        const lease = {
          lease_id: leaseSeq,
          holder: { owner: 'mcp', client: request.clientId || request.client_id },
          target_id: targetKey,
          ttl_ms: request.ttlMs ?? request.ttl_ms ?? 30_000,
        };
        activeByTarget.set(targetKey, lease.lease_id);
        leases.set(lease.lease_id, {
          clientId: request.clientId,
          client_id: request.client_id,
          targetId: targetKey,
          target_id: targetKey,
        });
        acquireLog.push({
          at: Date.now(),
          targetId: targetKey,
          leaseId: lease.lease_id,
          ttlMs: request.ttlMs,
          ttl_ms: request.ttl_ms,
        });
        return { ok: true, lease };
      },
      releaseRemoteLease: async (payload = {}) => {
        const leaseId = payload.leaseId ?? payload.lease_id;
        releaseLog.push({ at: Date.now(), leaseId, targetId: payload.targetId });
        const held = leases.get(leaseId);
        if (!held) return { ok: false, code: 'lease_not_found', message: 'lease not found' };
        if (payload.clientId !== held.clientId || payload.targetId !== held.targetId) {
          return { ok: false, code: 'lease_mismatch', message: 'lease mismatch' };
        }
        leases.delete(leaseId);
        if (activeByTarget.get(held.targetId) === leaseId) activeByTarget.delete(held.targetId);
        return { ok: true, released: leaseId };
      },
    },
  });
  const service = await createServiceForDriver(workDir, driver, {
    remoteActTimeoutMs: 180,
    remoteActLeaseTtlMs: 1_100,
  });
  try {
    const resA = await service.executeTool('cua_act', {
      targetId: targetA,
      actions: [{ kind: 'click', x: 700, y: 400 }],
      observeAfter: false,
    }, { settings: {} });
    await firstAEntered;
    assert.equal(resA.isError, true, resA.output);
    const outA = JSON.parse(resA.output);
    assert.equal(outA.ok, false);
    assert.equal(outA.code, 'remote_action_transport_timeout');
    assert.equal(outA.errorName, 'TimeoutError');
    assert.equal(outA.remoteRequestSent, true);
    assert.equal(outA.remoteOutcomePending, true);
    assert.equal(outA.domainLockHeldUntilSettled, true);
    assert.ok(Date.now() - firstAEnteredAt < 650, 'transport timeout should reject while the handler is still running');
    assert.equal(inFlight[targetA], 1);
    assert.equal(counts[targetA], 1);
    assert.equal(maxInFlight[targetA], 1);
    assert.equal(leases.size, 1);
    assert.equal(releaseLog.filter((entry) => entry.targetId === targetA).length, 0, 'transport timeout must not release the held lease');
    const acquireA = acquireLog.find((entry) => entry.targetId === targetA);
    assert.equal(acquireA.ttlMs, 1_100);
    assert.equal(acquireA.ttl_ms, 1_100);

    const resBusy = await service.executeTool('cua_act', {
      targetId: targetA,
      actions: [{ kind: 'click', x: 710, y: 400 }],
      observeAfter: false,
    }, { settings: {} });
    assert.equal(resBusy.isError, true, resBusy.output);
    const outBusy = JSON.parse(resBusy.output);
    assert.equal(outBusy.ok, false);
    assert.equal(outBusy.code, 'domain_busy');
    assert.equal(outBusy.authorizationDenied, true);
    assert.equal(outBusy.remoteRequestSent, false);
    assert.equal(counts[targetA], 1);
    assert.equal(maxInFlight[targetA], 1);
    assert.equal(releaseLog.filter((entry) => entry.targetId === targetA).length, 0);

    const resB = await service.executeTool('cua_act', {
      targetId: targetB,
      actions: [{ kind: 'click', x: 300, y: 300 }],
      observeAfter: false,
    }, { settings: {} });
    assert.ok(!resB.isError, resB.output);
    assert.equal(JSON.parse(resB.output).ok, true);
    assert.equal(counts[targetB], 1);
    assert.equal(maxInFlight[targetB], 1);
    assert.equal(leases.size, 1);
    assert.equal(activeByTarget.has(targetA), true);
    assert.equal(activeByTarget.has(targetB), false);

    const midwayDelay = 400 - (Date.now() - firstAEnteredAt);
    if (midwayDelay > 0) await sleep(midwayDelay);
    assert.ok(Date.now() - firstAEnteredAt < 850, 'midway assertion should still fall inside the remote handler');
    assert.equal(inFlight[targetA], 1);
    assert.equal(releaseLog.filter((entry) => entry.targetId === targetA).length, 0, 'lease must stay held while the timed-out handler remains active');

    const releaseDeadline = Date.now() + 2_500;
    while (leases.size > 0 && Date.now() < releaseDeadline) {
      await sleep(20);
    }
    assert.equal(leases.size, 0, 'fallback timer must eventually release the timed-out lease at lease expiry');
    assert.equal(activeByTarget.size, 0);
    const releasesA = releaseLog.filter((entry) => entry.targetId === targetA);
    assert.equal(releasesA.length, 1);
    assert.ok(releasesA[0].at - acquireA.at >= 1_000, `lease released too early after ${releasesA[0].at - acquireA.at}ms`);
    assert.equal(maxInFlight[targetA], 1);

    const resRetry = await service.executeTool('cua_act', {
      targetId: targetA,
      actions: [{ kind: 'click', x: 720, y: 400 }],
      observeAfter: false,
    }, { settings: {} });
    assert.ok(!resRetry.isError, resRetry.output);
    assert.equal(JSON.parse(resRetry.output).ok, true);
    assert.equal(counts[targetA], 2);
    assert.equal(maxInFlight[targetA], 1);
    assert.equal(leases.size, 0);
  } finally {
    await service.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});
