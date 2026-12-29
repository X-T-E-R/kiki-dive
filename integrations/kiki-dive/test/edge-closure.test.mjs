import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { mkdtemp, mkdir, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { EventEmitter } from 'node:events';
import { PassThrough } from 'node:stream';

import { createDiveService } from '../lib/dive-service.mjs';
import { definitions as DIVE_TOOLS } from '../lib/definitions.mjs';
import { buildDiveCliArgs, runDiveCli } from '../lib/dive-cli.mjs';
import { resolveZoomCropBounds } from '../lib/coordinates.mjs';
import { createCuaProviderServer as registerCuaProvider } from './loopback-provider.mjs';

const TINY_PNG_BASE64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=';

async function makeTmpDir(label) {
  return mkdtemp(path.join(os.tmpdir(), `kiki-dive-edge-${label}-`));
}

function createMockDriver(overrides = {}) {
  let obsSeq = 0;
  const state = {
    monitors: [
      {
        id: '\\\\.\\DISPLAY1',
        index: 0,
        deviceName: '\\\\.\\DISPLAY1',
        primary: true,
        bounds: { x: 0, y: 0, width: 3840, height: 2160 },
        dpiX: 192,
        scaleFactor: 2,
      },
      {
        id: '\\\\.\\DISPLAY2',
        index: 1,
        deviceName: '\\\\.\\DISPLAY2',
        primary: false,
        bounds: { x: 3840, y: 0, width: 2560, height: 1600 },
        dpiX: 216,
        scaleFactor: 2.25,
      },
    ],
    cursor: { x: 400, y: 300 },
    clicks: [],
    moves: [],
    batches: [],
    stopCalls: 0,
    resumeCalls: [],
    captures: [],
    sessionState: 'Active',
    ...overrides.initialState,
  };

  const driver = {
    backend: overrides.backend || 'legacy',
    state,
    getReadyInfo() {
      return {
        capabilities: overrides.capabilities || [
          'screenshot', 'zoom', 'grid', 'som', 'accessibility',
          'click', 'move', 'drag', 'scroll', 'type', 'key', 'hold_key',
          'clipboard', 'windows', 'takeover',
        ],
        mode: overrides.mode || 'embedded',
      };
    },
    async listMonitors() {
      return {
        monitors: state.monitors.map((m) => ({ ...m, bounds: { ...m.bounds } })),
        virtualScreen: { x: 0, y: 0, width: 6400, height: 2160 },
        cursor: { ...state.cursor },
      };
    },
    async getCursorPos() {
      return { ...state.cursor };
    },
    async capture(params) {
      state.captures.push(params);
      if (overrides.capture) return overrides.capture(params, state);
      obsSeq += 1;
      return {
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: 1280, height: 720 },
        logicalSize: { width: params.targetW, height: params.targetH },
        targetOrigin: { x: params.originX, y: params.originY },
        cropBounds: params.hasCrop
          ? { x: params.cropX, y: params.cropY, width: params.cropW, height: params.cropH }
          : null,
        cursor: { ...state.cursor },
        foregroundWindow: {
          hwnd: '0x1203770',
          windowId: '0x1203770',
          title: 'SandboxApp',
          processName: 'sandbox.exe',
          className: 'SandboxClass',
          bounds: { x: 100, y: 100, width: 1200, height: 800 },
        },
        accessibility: [],
        observationId: overrides.omitObservationId ? undefined : obsSeq,
        sameFrameZoomAvailable: overrides.sameFrameZoomAvailable !== undefined ? overrides.sameFrameZoomAvailable : true,
      };
    },
    async mouseClick(params) {
      state.clicks.push(params);
      if (overrides.mouseClick) return overrides.mouseClick(params, state);
      state.cursor = { x: params.screenX, y: params.screenY };
      return { ok: true, blocked: false, cursor: { ...state.cursor } };
    },
    async mouseMove(x, y) {
      state.moves.push({ x, y });
      state.cursor = { x, y };
      return { ok: true, blocked: false, cursor: { ...state.cursor } };
    },
    async mouseDown(params) {
      return { ok: true, blocked: false, ...params };
    },
    async mouseUp(params) {
      return { ok: true, blocked: false, ...params };
    },
    async mouseDrag(params) {
      state.cursor = { x: params.endX, y: params.endY };
      return { ok: true, blocked: false, cursor: { ...state.cursor } };
    },
    async mouseScroll(params) {
      return { ok: true, blocked: false, cursor: { x: params.screenX, y: params.screenY } };
    },
    async typeText(params) {
      return { ok: true, blocked: false, mode: params.mode || 'auto', length: String(params.text ?? '').length };
    },
    async keyChord(keys) {
      if (overrides.keyChord) return overrides.keyChord(keys, state);
      return { ok: true, blocked: false };
    },
    async holdKey(key, durationMs) {
      if (overrides.holdKey) return overrides.holdKey(key, durationMs, state);
      return { ok: true, blocked: false };
    },
    async clipboardGet() {
      if (overrides.clipboardGet) return overrides.clipboardGet(state);
      return { text: '', hasText: false, formats: [] };
    },
    async clipboardSet(text) {
      return { ok: true, length: String(text).length };
    },
    async listWindows(query) {
      if (overrides.listWindows) return overrides.listWindows(query, state);
      return { windows: [] };
    },
    async focusWindow(hwnd) {
      if (overrides.focusWindow) return overrides.focusWindow(hwnd, state);
      return { hwnd, windowId: hwnd, title: 'Focused' };
    },
    async restoreWindow(hwnd) {
      if (overrides.restoreWindow) return overrides.restoreWindow(hwnd, state);
      return { hwnd, windowId: hwnd, title: 'Restored' };
    },
    async stop() {
      state.stopCalls += 1;
      state.sessionState = 'Paused';
      return { ok: true };
    },
    async resume(opts) {
      state.resumeCalls.push(opts || {});
      state.sessionState = 'Active';
      return { ok: true };
    },
    async status() {
      return { ok: true, session: { state: state.sessionState, generation_id: 1, execution_epoch: 1 } };
    },
    async releaseAllInputs() {
      return { ok: true };
    },
    async dispose() {},
  };

  if (overrides.executeBatch) {
    driver.executeBatch = async (steps, params) => {
      state.batches.push({ steps, params });
      return overrides.executeBatch(steps, params, state);
    };
  }
  return driver;
}

function makeFakeCliSpawner(handler) {
  return (bin, args, opts) => {
    const child = new EventEmitter();
    child.stdout = new PassThrough();
    child.stderr = new PassThrough();
    child.kill = () => { child.killed = true; };
    queueMicrotask(async () => {
      try {
        const res = await handler(bin, args, opts);
        if (res.stdout) child.stdout.write(res.stdout);
        if (res.stderr) child.stderr.write(res.stderr);
        child.stdout.end();
        child.stderr.end();
        child.emit('close', res.code ?? 0, null);
      } catch (err) {
        child.emit('error', err);
      }
    });
    return child;
  };
}

test('P0 Performance routing: local observe/act never polls remote providers, and remote target only queries its owning provider', async () => {
  const workDir = await makeTmpDir('perf-routing');
  const busDir = path.join(workDir, 'bus');
  await mkdir(busDir, { recursive: true });

  let hangTargetsHits = 0;
  let fastTargetsHits = 0;
  const openHangSockets = new Set();

  // Create a hanging remote provider server that stalls /v1/targets for 10s
  const hangServer = http.createServer((req, res) => {
    if (req.url === '/v1/targets') {
      hangTargetsHits += 1;
      const timer = setTimeout(() => {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ ok: true, targets: [] }));
      }, 10_000);
      timer.unref?.();
      openHangSockets.add(timer);
      res.on('close', () => clearTimeout(timer));
      return;
    }
    res.writeHead(404).end();
  });
  await new Promise((resolve) => hangServer.listen(0, '127.0.0.1', resolve));
  const hangPort = hangServer.address().port;
  await writeFile(
    path.join(busDir, 'v42-hanging.json'),
    JSON.stringify({
      schema: 'kiki.cua.provider.v1',
      providerId: 'v42-hanging',
      displayName: 'Hanging V42 Provider',
      endpoint: `http://127.0.0.1:${hangPort}`,
      token: 'tok-hang',
      pid: process.pid,
      updatedAtMs: Date.now(),
    }),
  );

  const fastProvider = await registerCuaProvider({
    busDir,
    providerId: 'kiki-uu-remote',
    displayName: 'Fast UU Provider',
    handlers: {
      async listTargets() {
        fastTargetsHits += 1;
        return [{
          id: 'uu:fast-1',
          kind: 'remote-desktop',
          label: 'Fast Remote',
          platform: 'win32',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot', 'click'],
        }];
      },
      async observe() {
        return {
          ok: true,
          imageBase64: TINY_PNG_BASE64,
          imageSize: { width: 1, height: 1 },
          logicalSize: { width: 1280, height: 720 },
        };
      },
      async act(body) {
        return { ok: true, executed: body.actions.length, results: [{ kind: 'click', ok: true }] };
      },
    },
  });

  const drv = createMockDriver();
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // Local observe & act must complete fast with ZERO remote provider HTTP calls
    const t0 = Date.now();
    const localObs = await svc.executeTool('dive_observe', { targetId: 'local:primary' }, {});
    const localAct = await svc.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: true,
      settleMs: 0,
    }, {});
    const localElapsedMs = Date.now() - t0;
    assert.equal(Boolean(localObs.isError), false);
    assert.equal(JSON.parse(localAct.output).code, 'device_runtime_unavailable');
    assert.equal(hangTargetsHits, 0, 'local path must make 0 HTTP calls to hanging remote provider');
    assert.equal(fastTargetsHits, 0, 'local path must make 0 HTTP calls to fast remote provider');
    assert.ok(localElapsedMs < 2000, `local observe+act took ${localElapsedMs}ms`);

    // Remote uu:fast-1 observe & act must ONLY query kiki-uu-remote (0 hits to v42-hanging!)
    const t1 = Date.now();
    const remoteObs = await svc.executeTool('dive_observe', { targetId: 'uu:fast-1' }, {});
    const remoteAct = await svc.executeTool('dive_act', {
      targetId: 'uu:fast-1',
      actions: [{ kind: 'click', x: 300, y: 300 }],
      observeAfter: false,
    }, {});
    const remoteElapsedMs = Date.now() - t1;
    assert.equal(Boolean(remoteObs.isError), false, JSON.stringify(remoteObs));
    assert.equal(JSON.parse(remoteAct.output).code, 'device_runtime_unavailable');
    assert.equal(hangTargetsHits, 0, 'remote uu:* lookup must not touch hanging v42 provider');
    assert.ok(fastTargetsHits >= 1);
    assert.ok(remoteElapsedMs < 2000, `remote observe+act took ${remoteElapsedMs}ms`);
  } finally {
    for (const timer of openHangSockets) clearTimeout(timer);
    await svc.dispose();
    await fastProvider.close();
    await new Promise((resolve) => hangServer.close(resolve));
    await rm(workDir, { recursive: true, force: true });
  }
});

test('P0 Target consistency: offline selected remote target freezes selectedTargetId and returns target_unavailable without touching local desktop', async () => {
  const workDir = await makeTmpDir('target-freeze');
  const busDir = path.join(workDir, 'bus');
  await mkdir(busDir, { recursive: true });

  let remoteOnline = true;
  const provider = await registerCuaProvider({
    busDir,
    providerId: 'kiki-uu-remote',
    displayName: 'UU Remote',
    handlers: {
      async listTargets() {
        if (!remoteOnline) return [];
        return [{
          id: 'uu:workstation-7',
          kind: 'remote-desktop',
          label: 'Workstation 7',
          platform: 'win32',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot', 'click'],
        }];
      },
      async observe() {
        return { ok: true, imageBase64: TINY_PNG_BASE64, imageSize: { width: 1, height: 1 }, logicalSize: { width: 1280, height: 720 } };
      },
    },
  });

  const drv = createMockDriver();
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    const sel = await svc.executeTool('dive_targets', { action: 'select', targetId: 'uu:workstation-7' }, {});
    assert.equal(Boolean(sel.isError), false, sel.output);
    assert.equal(JSON.parse(sel.output).selectedTargetId, 'uu:workstation-7');

    // Remote target goes offline
    remoteOnline = false;

    // Listing targets must NOT silently snap selectedTargetId back to local:primary
    const listRes = await svc.executeTool('dive_targets', { action: 'list' }, {});
    assert.equal(JSON.parse(listRes.output).selectedTargetId, 'uu:workstation-7');

    const actRes = await svc.executeTool('dive_act', {
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(actRes.isError, true);
    const actJson = JSON.parse(actRes.output);
    assert.equal(actJson.code, 'device_runtime_unavailable');
    assert.equal(drv.state.clicks.length, 0, 'must never fall back to local desktop');

    // dive_observe without targetId must also fail with target_unavailable
    const obsRes = await svc.executeTool('dive_observe', {}, {});
    assert.equal(obsRes.isError, true);
    assert.equal(JSON.parse(obsRes.output).code, 'target_unavailable');

    // Explicitly selecting local:primary unfreezes
    const resetSel = await svc.executeTool('dive_targets', { action: 'select', targetId: 'local:primary' }, {});
    assert.equal(Boolean(resetSel.isError), false);
    assert.equal(JSON.parse(resetSel.output).selectedTargetId, 'local:primary');
  } finally {
    await svc.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('P0 dive_run: reasoningEffort, unverified_completion on exit 0 without completed:true, and executionTargetId vs observedTargetId honesty', async () => {
  const workDir = await makeTmpDir('dive-run-honesty');
  const busDir = path.join(workDir, 'bus');
  const binDir = path.join(workDir, 'bin');
  await mkdir(busDir, { recursive: true });
  await mkdir(binDir, { recursive: true });
  const fakeBin = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeBin, 'fake');

  // 1) buildDiveCliArgs optional reasoningEffort
  assert.equal(buildDiveCliArgs({ prompt: 'hi' }).includes('--reasoning-effort'), false);
  const effortArgs = buildDiveCliArgs({ prompt: 'hi', reasoningEffort: 'high' });
  const effortIdx = effortArgs.indexOf('--reasoning-effort');
  assert.ok(effortIdx >= 0, `missing --reasoning-effort in ${JSON.stringify(effortArgs)}`);
  assert.equal(effortArgs[effortIdx + 1], 'high');
  const badEffort = await runDiveCli({ prompt: 'hi', reasoningEffort: 'extreme', binaryPath: fakeBin });
  assert.equal(badEffort.ok, false);
  assert.equal(badEffort.code, 'invalid_input');

  const provider = await registerCuaProvider({
    busDir,
    providerId: 'kiki-uu-remote',
    displayName: 'UU Remote',
    handlers: {
      async listTargets() {
        return [{
          id: 'uu:remote-9',
          kind: 'remote-desktop',
          label: 'Remote 9',
          platform: 'win32',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot'],
        }];
      },
      async observe() {
        return { ok: true, imageBase64: TINY_PNG_BASE64, imageSize: { width: 1, height: 1 }, logicalSize: { width: 1280, height: 720 } };
      },
    },
  });

  let cliPayload = { summary: 'missing completed flag' };
  const spawnedArgs = [];
  const drv = createMockDriver();
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
    cliSpawnProcess: makeFakeCliSpawner((_bin, args) => {
      spawnedArgs.push(args);
      return { code: 0, stdout: JSON.stringify(cliPayload) + '\n', stderr: '' };
    }),
  });
  try {
    // Select remote target first
    await svc.executeTool('dive_targets', { action: 'select', targetId: 'uu:remote-9' }, {});

    // 2) Exit 0 without completed:true -> must fail as unverified_completion
    const unverified = await svc.executeTool('dive_run', {
      prompt: 'Do task',
      reasoningEffort: 'medium',
      observeAfter: false,
    }, { settings: { cliBinaryPath: fakeBin } });
    assert.equal(unverified.isError, true);
    const unverifiedJson = JSON.parse(unverified.output);
    assert.equal(unverifiedJson.ok, false);
    assert.equal(unverifiedJson.code, 'unverified_completion');
    assert.equal(unverifiedJson.verified, false);
    assert.ok(spawnedArgs.at(-1).includes('--reasoning-effort'));
    assert.ok(spawnedArgs.at(-1).includes('medium'));

    // 3) Exit 0 with completed:true (no verified/actions_executed proof) -> observes local:primary, completed:true, observationMatchesExecutionTarget:false, verified:false
    cliPayload = { completed: true, summary: 'Done locally', session_id: 's1' };
    const localRun = await svc.executeTool('dive_run', {
      prompt: 'Done locally',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } });
    assert.equal(Boolean(localRun.isError), false);
    const localRunJson = JSON.parse(localRun.output[0].text);
    assert.equal(localRunJson.targetId, 'local:primary');
    assert.equal(localRunJson.executionTargetId, 'local:primary');
    assert.equal(localRunJson.observedTargetId, 'local:primary');
    assert.equal(localRunJson.observationMatchesExecutionTarget, false);
    assert.equal(localRunJson.verified, false);
    assert.equal(localRunJson.runResult.completed, true);

    // 3b) Exit 0 with explicit verified:true + matching primary observeAfter -> verified:true
    cliPayload = { completed: true, verified: true, actions_planned: 2, actions_executed: 2, summary: 'Verified locally', session_id: 's2' };
    const verifiedRun = await svc.executeTool('dive_run', {
      prompt: 'Verified locally',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } });
    assert.equal(Boolean(verifiedRun.isError), false);
    const verifiedRunJson = JSON.parse(verifiedRun.output[0].text);
    assert.equal(verifiedRunJson.observationMatchesExecutionTarget, true);
    assert.equal(verifiedRunJson.verified, true);

    // 4) Explicitly requesting remote observe target -> verified:false + verificationWarning
    const mismatchRun = await svc.executeTool('dive_run', {
      prompt: 'Done locally but observe remote',
      targetId: 'uu:remote-9',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } });
    assert.equal(Boolean(mismatchRun.isError), false);
    const mismatchJson = JSON.parse(mismatchRun.output[0].text);
    assert.equal(mismatchJson.executionTargetId, 'local:primary');
    assert.equal(mismatchJson.observedTargetId, 'uu:remote-9');
    assert.equal(mismatchJson.observationMatchesExecutionTarget, false);
    assert.equal(mismatchJson.verified, false);
    assert.ok(typeof mismatchJson.verificationWarning === 'string' && mismatchJson.verificationWarning.length > 0);
  } finally {
    await svc.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('B2, B3, B4, B12, B13: takeover observe semantics + SoM cap, occlusion/taskbar filtering, unified schema, non-null observationId', async () => {
  const workDir = await makeTmpDir('som-and-b2');
  let blockCaptureWithTerminated = false;

  const noisySomNodes = [
    // Valid foreground nodes
    { somId: 1, role: 'Button', name: 'Save', automationId: 'btnSave', bounds: { x: 200, y: 200, width: 120, height: 40 }, ownerHwnd: '0x1203770' },
    // Duplicate center of Save button (should be deduped)
    { somId: 2, role: 'Button', name: 'SaveDup', automationId: '', bounds: { x: 201, y: 201, width: 120, height: 40 }, ownerHwnd: '0x1203770' },
    // Occluded node (must be filtered)
    { somId: 3, role: 'Button', name: 'BehindDialog', occluded: true, bounds: { x: 250, y: 250, width: 100, height: 40 }, ownerHwnd: '0x1203770' },
    // Background window node (different ownerHwnd, must be filtered)
    { somId: 4, role: 'Button', name: 'KikiBgButton', bounds: { x: 300, y: 300, width: 100, height: 40 }, ownerHwnd: '0x999999' },
    // Taskbar node (Shell_TrayWnd, must be filtered)
    { somId: 5, role: 'Button', name: 'Start', bounds: { x: 10, y: 2120, width: 48, height: 40 }, ownerClassName: 'Shell_TrayWnd' },
    // Outside foreground bounds (must be filtered)
    { somId: 6, role: 'Button', name: 'OutsideFg', bounds: { x: 2500, y: 1500, width: 100, height: 40 } },
    // Multi-line Document control inside foreground bounds
    { somId: 7, role: 'Document', name: 'txtMulti', automationId: 'txtMulti', bounds: { x: 220, y: 350, width: 600, height: 200 }, ownerHwnd: '0x1203770' },
  ];
  for (let i = 0; i < 40; i += 1) {
    noisySomNodes.push({
      somId: 10 + i,
      role: 'ListItem',
      name: `Row ${i}`,
      bounds: { x: 220 + (i % 4) * 140, y: 560 + Math.floor(i / 4) * 30, width: 120, height: 24 },
      ownerHwnd: '0x1203770',
    });
  }

  const drv = createMockDriver({
    omitObservationId: true,
    sameFrameZoomAvailable: undefined,
    capture(params) {
      if (blockCaptureWithTerminated) {
        const err = new Error('action blocked by session state (Terminated)');
        err.code = 'blocked';
        throw err;
      }
      return {
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: 1280, height: 720 },
        logicalSize: { width: params.targetW, height: params.targetH },
        targetOrigin: { x: params.originX, y: params.originY },
        cursor: { x: 400, y: 300 },
        foregroundWindow: {
          hwnd: '0x1203770',
          title: 'SandboxApp',
          processName: 'sandbox.exe',
          className: 'SandboxClass',
          bounds: { x: 100, y: 100, width: 1200, height: 900 },
        },
        accessibility: params.overlay === 'som' ? noisySomNodes : [],
      };
    },
  });

  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // 1) SoM with maxAccessibilityNodes: 8
    const somRes = await svc.executeTool('dive_observe', {
      overlay: 'som',
      includeAccessibility: true,
      maxAccessibilityNodes: 8,
    }, {});
    assert.equal(Boolean(somRes.isError), false);
    const somJson = JSON.parse(somRes.output[0].text);
    assert.equal(somJson.accessibility.length, 8, 'SoM must enforce maxAccessibilityNodes');
    assert.equal(drv.state.captures.at(-1).maxAccessibilityNodes, 8);
    const names = somJson.accessibility.map((n) => n.name);
    assert.ok(names.includes('Save'));
    assert.ok(names.includes('txtMulti'));
    assert.ok(!names.includes('SaveDup'), 'duplicate center must be deduped');
    assert.ok(!names.includes('BehindDialog'), 'occluded node must be filtered');
    assert.ok(!names.includes('KikiBgButton'), 'background window node must be filtered');
    assert.ok(!names.includes('Start'), 'taskbar node must be filtered');
    assert.ok(!names.includes('OutsideFg'), 'outside foreground bounds node must be filtered');

    // Unified superset schema checks (B12/B13) + R1-03 honest sameFrameZoomAvailable
    assert.ok(Number.isInteger(somJson.observationId) && somJson.observationId > 0);
    assert.equal(somJson.screenshotId, String(somJson.observationId));
    assert.equal(somJson.sameFrameZoomAvailable, false, 'non-bridge SoM shot must not claim sameFrameZoomAvailable');
    assert.ok(somJson.accessibilitySummary && somJson.accessibilitySummary.nodeCount === 8);
    assert.equal(somJson.accessibilitySummary.truncated, true);
    for (const key of ['hwnd', 'windowId', 'title', 'app', 'processName', 'processId', 'className', 'bounds', 'dpi', 'scaleFactor', 'isMinimized', 'isMaximized', 'isForeground', 'isElevated', 'editable']) {
      assert.ok(key in somJson.foregroundWindow, `foregroundWindow missing key ${key}`);
    }
    for (const key of ['somId', 'node_ref', 'role', 'name', 'label', 'automationId', 'bounds', 'centerNorm1000', 'is_password', 'states']) {
      assert.ok(key in somJson.accessibility[0], `accessibility node missing key ${key}`);
    }

    const readOnlyObs = await svc.executeTool('dive_observe', {}, {});
    assert.equal(Boolean(readOnlyObs.isError), false);
    const readOnlyJson = JSON.parse(readOnlyObs.output[0].text);
    assert.equal(readOnlyJson.takeoverActive, null);
    assert.equal(readOnlyJson.controlledBy, null);

    // 3) B2: When backend throws blocked/Terminated -> preserve raw capture error honestly (never fabricate human_takeover_active on read-only observe)
    blockCaptureWithTerminated = true;
    const blockedObs = await svc.executeTool('dive_observe', {}, {});
    assert.equal(blockedObs.isError, true);
    const blockedJson = JSON.parse(blockedObs.output);
    assert.equal(blockedJson.code, 'blocked');
    assert.notEqual(blockedJson.code, 'human_takeover_active');
    assert.equal(blockedJson.error, blockedJson.message);
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('B5, B6, B17: screenshotId/observationId geometry guard, out-of-bounds invalid_zoom_bounds, clamped hint, and derivedFromSource cursor preservation', async () => {
  const workDir = await makeTmpDir('b5-b6-b17');
  const drv = createMockDriver({
    capture(params, state) {
      if (params.hasCrop) {
        return {
          imageBase64: TINY_PNG_BASE64,
          mimeType: 'image/png',
          imageSize: { width: 500, height: 281 },
          logicalSize: { width: params.targetW, height: params.targetH },
          targetOrigin: { x: params.originX, y: params.originY },
          cropBounds: { x: params.cropX, y: params.cropY, width: params.cropW, height: params.cropH },
          // Simulate derivedFromSource omitting cursor
          cursor: null,
          derivedFromSource: true,
          observationId: 10,
          sameFrameZoomAvailable: true,
        };
      }
      return {
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: 1280, height: 720 },
        logicalSize: { width: params.targetW, height: params.targetH },
        targetOrigin: { x: params.originX, y: params.originY },
        cursor: { ...state.cursor },
        observationId: 10,
        sameFrameZoomAvailable: true,
      };
    },
  });

  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // Direct coordinate check for B6
    assert.throws(
      () => resolveZoomCropBounds({ x: 2000, y: -100, width: 500, height: 500 }, { coordinateMode: 'normalized_1000', logicalSize: { width: 3840, height: 2160 } }),
      (err) => err?.code === 'invalid_zoom_bounds',
    );
    assert.throws(
      () => resolveZoomCropBounds({ x: 100, y: 100, width: 0, height: 50 }, { coordinateMode: 'normalized_1000', logicalSize: { width: 3840, height: 2160 } }),
      (err) => err?.code === 'invalid_zoom_bounds',
    );

    // 1) Initial full observe -> public view ID is monotonic & independent from bridge source frame ID (10)
    const obs = await svc.executeTool('dive_observe', {}, {});
    const obsJson = JSON.parse(obs.output[0].text);
    assert.ok(Number.isInteger(obsJson.observationId) && obsJson.observationId > 0);
    assert.equal(obsJson.screenshotId, String(obsJson.observationId));
    assert.equal(obsJson.sameFrameZoomAvailable, true);
    assert.deepEqual(obsJson.cursor, { x: 400, y: 300 });

    // 2) B6: Completely out-of-bounds zoom fails with invalid_zoom_bounds
    const oobZoom = await svc.executeTool('dive_observe', {
      zoom: { x: 2000, y: -100, width: 500, height: 500 },
      coordinateMode: 'normalized_1000',
    }, {});
    assert.equal(oobZoom.isError, true);
    assert.equal(JSON.parse(oobZoom.output).code, 'invalid_zoom_bounds');

    // 3) B17: Partially out-of-bounds zoom clamps, reports clamped:true + requestedBounds, preserves cursor, and gets a NEW monotonic view ID
    const partialZoom = await svc.executeTool('dive_observe', {
      zoom: { x: 100, y: 100, width: 5000, height: 5000 },
      coordinateMode: 'normalized_1000',
    }, {});
    assert.equal(Boolean(partialZoom.isError), false, JSON.stringify(partialZoom));
    const partialZoomJson = JSON.parse(partialZoom.output[0].text);
    assert.equal(partialZoomJson.clamped, true);
    assert.equal(partialZoomJson.zoomClamped, true);
    assert.ok(partialZoomJson.requestedBounds);
    assert.ok(partialZoomJson.observationId > obsJson.observationId, 'zoomed view must advance public observationId');
    assert.deepEqual(partialZoomJson.cursor, { x: 400, y: 300 }, 'derivedFromSource must preserve cursor');

  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('B11, B18: monitor aliases and 6-tool schema contract', async () => {
  const workDir = await makeTmpDir('b9-b18');
  const drv = createMockDriver({
    listWindows() {
      return {
        windows: [{
          hwnd: '0x1203770',
          windowId: '0x1203770',
          title: 'SandboxApp',
          className: 'SandboxClass',
          processId: 4242,
          processName: 'sandbox.exe',
          bounds: { x: 100, y: 120, width: 1200, height: 800 },
          dpi: 144,
          scaleFactor: 1.5,
          isMinimized: false,
          isMaximized: false,
          isForeground: true,
          isElevated: false,
        }],
      };
    },
    focusWindow(hwnd) {
      if (hwnd === '0xDEAD9999') {
        const err = new Error('desktop error: focus_window failed: window 0xDEAD9999 is no longer open');
        err.code = 'desktop';
        throw err;
      }
      // Return minimal 6-field object like Rust bridge does
      return {
        hwnd,
        windowId: hwnd,
        title: 'SandboxApp',
        className: 'SandboxClass',
        processName: 'sandbox.exe',
        app: 'sandbox.exe',
      };
    },
    restoreWindow(hwnd) {
      if (hwnd === '0xDEAD9999') {
        throw new Error('Window handle not found: 0xDEAD9999');
      }
      return { hwnd, windowId: hwnd };
    },
    keyChord(keys) {
      const err = new Error(`NotARealKeyName`);
      err.code = 'invalid_input';
      throw err;
    },
    holdKey(key) {
      throw new Error(`Unsupported key identifier: ${key}`);
    },
    mouseClick(params) {
      if (params.modifiers?.includes('hyper')) {
        throw new Error('Unsupported key identifier: hyper');
      }
      return { ok: true, blocked: false, cursor: { x: params.screenX, y: params.screenY } };
    },
    clipboardGet() {
      return { text: '', hasText: false, formats: ['PNG', 'CF_DIB'] };
    },
  });

  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // B11: local:monitor-0, local:monitor-1, \\.\DISPLAY2, //./DISPLAY2 all resolve cleanly
    for (const alias of ['local:monitor-0', 'local:monitor-1', '\\\\.\\DISPLAY2', '//./DISPLAY2']) {
      const sel = await svc.executeTool('dive_targets', { action: 'select', targetId: alias }, {});
      assert.equal(Boolean(sel.isError), false, `alias ${alias} failed: ${sel.output}`);
    }
    await svc.executeTool('dive_targets', { action: 'select', targetId: 'local:primary' }, {});

    // B18: strictly 6 tools, schema exposes screenshotId/observationId, reasoningEffort, contract/control schemas, and double/right click docs
    assert.deepEqual(DIVE_TOOLS.map((t) => t.name), ['dive_targets', 'dive_observe', 'dive_act', 'dive_windows', 'dive_run', 'dive_control']);
    const actTool = DIVE_TOOLS.find((t) => t.name === 'dive_act');
    assert.ok(actTool.parameters.properties.screenshotId);
    assert.ok(actTool.parameters.properties.observationId);
    assert.match(actTool.parameters.properties.actions.items.properties.kind.description, /count\s*[:=]\s*2/);
    assert.match(actTool.parameters.properties.actions.items.properties.kind.description, /button\s*[:=]\s*"right"/);
    const runTool = DIVE_TOOLS.find((t) => t.name === 'dive_run');
    assert.ok(runTool.parameters.properties.reasoningEffort);
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});
