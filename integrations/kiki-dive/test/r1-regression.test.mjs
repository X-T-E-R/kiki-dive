import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { EventEmitter } from 'node:events';
import { mkdtemp, mkdir, rm, writeFile } from 'node:fs/promises';

import { createDiveService } from '../lib/dive-service.mjs';
import { REASONING_EFFORTS, definitions as TOOL_DEFINITIONS } from '../lib/definitions.mjs';
import { createCuaProviderServer as registerCuaProvider } from './loopback-provider.mjs';

const TINY_PNG_BASE64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a2fUAAAAASUVORK5CYII=';

async function makeTmpDir(prefix = 'kiki-dive-r1-') {
  return mkdtemp(path.join(os.tmpdir(), prefix));
}

function makeFakeCliSpawner(handler) {
  return (bin, args, _opts) => {
    const child = new EventEmitter();
    child.stdout = new EventEmitter();
    child.stderr = new EventEmitter();
    child.kill = () => {};
    queueMicrotask(() => {
      const res = handler(bin, args) || { code: 0, stdout: '', stderr: '' };
      if (res.stdout) child.stdout.emit('data', Buffer.from(res.stdout, 'utf8'));
      if (res.stderr) child.stderr.emit('data', Buffer.from(res.stderr, 'utf8'));
      child.emit('close', res.code ?? 0, null);
    });
    return child;
  };
}

async function startLoopbackProvider(busDir, {
  providerId = 'r1-provider',
  targetId = 'uu:r1-remote',
  initialTakeoverActive = false,
  nativeScreenshotId = 'remote-shot-r1',
  onTakeover = null,
  onAct = null,
} = {}) {
  const token = 'r1-provider-token-0123456789abcdef';
  const humanPanelToken = 'r1-human-panel-token-0123456789abcdef';
  const calls = { targets: 0, observe: [], act: [], takeover: [] };
  let takeoverActive = initialTakeoverActive;

  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const body = chunks.length > 0 ? JSON.parse(Buffer.concat(chunks).toString('utf8')) : {};
    res.setHeader('content-type', 'application/json');

    if (req.url === '/v1/targets' && req.method === 'GET') {
      calls.targets += 1;
      res.end(JSON.stringify({
        ok: true,
        targets: [{
          id: targetId,
          label: 'R1 Remote Desktop',
          kind: 'remote-desktop',
          online: true,
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['observe', 'act', 'takeover', 'click', 'move', 'wait'],
          takeoverActive,
          controlledBy: takeoverActive ? 'human' : 'agent',
        }],
      }));
      return;
    }

    if (req.url === '/v1/observe' && req.method === 'POST') {
      calls.observe.push(body);
      res.end(JSON.stringify({
        ok: true,
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: 1280, height: 720 },
        logicalSize: { width: 1280, height: 720 },
        ...(nativeScreenshotId ? { screenshotId: nativeScreenshotId } : {}),
        takeoverActive,
        controlledBy: takeoverActive ? 'human' : 'agent',
      }));
      return;
    }

    if (req.url === '/v1/takeover' && req.method === 'POST') {
      const fromHumanPanelHeader = req.headers['x-kiki-human-panel-token'] === humanPanelToken
        || req.headers['x-kiki-human-panel'] === '1'
        || req.headers['x-kiki-human-panel'] === 'true'
        || body.fromHumanPanel === true;
      calls.takeover.push({ body, fromHumanPanelHeader, headers: { ...req.headers } });
      if (onTakeover) {
        const custom = onTakeover({ body, fromHumanPanelHeader, state: { takeoverActive } });
        if (custom) {
          if (custom.nextTakeoverActive !== undefined) takeoverActive = custom.nextTakeoverActive;
          res.end(JSON.stringify(custom.response));
          return;
        }
      }
      if (!fromHumanPanelHeader && takeoverActive && body.active === false) {
        res.end(JSON.stringify({
          ok: false,
          code: 'human_takeover_active',
          takeoverActive: true,
          controlledBy: 'human',
          message: 'Remote human takeover cannot be released without human panel.',
        }));
        return;
      }
      takeoverActive = Boolean(body.active);
      res.end(JSON.stringify({
        ok: true,
        targetId,
        takeoverActive,
        controlledBy: takeoverActive ? 'human' : 'agent',
      }));
      return;
    }

    if (req.url === '/v1/act' && req.method === 'POST') {
      calls.act.push(body);
      if (onAct) {
        const custom = onAct(body, { takeoverActive });
        if (custom) {
          res.end(JSON.stringify(custom));
          return;
        }
      }
      if (takeoverActive && !body.overrideHumanTakeover) {
        res.end(JSON.stringify({
          ok: false,
          code: 'human_takeover_active',
          takeoverActive: true,
          controlledBy: 'human',
        }));
        return;
      }
      res.end(JSON.stringify({
        ok: true,
        executed: Array.isArray(body.actions) ? body.actions.length : 0,
        results: (body.actions || []).map((a) => ({ kind: a.kind, ok: true, outcome: 'executed' })),
      }));
      return;
    }

    res.statusCode = 404;
    res.end(JSON.stringify({ ok: false, error: 'not_found' }));
  });

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  await mkdir(busDir, { recursive: true });
  await writeFile(path.join(busDir, `${providerId}.json`), JSON.stringify({
    protocol: 'kiki.cua.provider.v1',
    providerId,
    displayName: providerId,
    endpoint: `http://127.0.0.1:${port}`,
    authToken: token,
    humanPanelToken,
    pid: process.pid,
    updatedAtMs: Date.now(),
  }), 'utf8');

  return {
    calls,
    setExternalTakeover(active) { takeoverActive = Boolean(active); },
    getTakeover() { return takeoverActive; },
    close: () => new Promise((resolve) => {
      server.closeAllConnections?.();
      server.close(resolve);
    }),
  };
}

function createR1MockDriver(overrides = {}) {
  const state = {
    coreSessionState: 'Active',
    coreObservationId: null,
    generationId: 1,
    executionEpoch: 1,
    stopCalls: 0,
    resumeCalls: [],
    releaseCalls: 0,
    executeBatchCalls: [],
    clicks: [],
    listWindowsCalls: 0,
    monitors: [
      { id: '\\\\.\\DISPLAY1', deviceName: '\\\\.\\DISPLAY1', index: 0, primary: true, bounds: { x: 0, y: 0, width: 3840, height: 2160 }, scaleFactor: 2, dpiX: 192 },
      { id: '\\\\.\\DISPLAY2', deviceName: '\\\\.\\DISPLAY2', index: 1, primary: false, bounds: { x: 3840, y: -709, width: 2560, height: 1600 }, scaleFactor: 1.5, dpiX: 144 },
    ],
    windows: [],
    capabilities: overrides.capabilities ?? ['monitors', 'capture', 'cursor', 'executeBatch', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'windows_list', 'windows_focus'],
  };

  return {
    state,
    backend: overrides.backend || 'rust-bridge',
    platform: 'win32',
    isReady: () => true,
    getReadyInfo: () => ({ capabilities: state.capabilities, mode: overrides.mode || 'embedded' }),
    getCapabilities: () => state.capabilities,
    status: async () => {
      if (overrides.status) return overrides.status(state);
      return {
        ok: true,
        capabilities: state.capabilities,
        session: {
          state: state.coreSessionState,
          generation_id: state.generationId,
          execution_epoch: state.executionEpoch,
          observation_id: state.coreObservationId,
        },
        coexistence: { operation_mode: 'preferred', auto_yield: false, deadband_px: 0 },
      };
    },
    listMonitors: async () => ({
      monitors: state.monitors,
      virtualScreen: { x: 0, y: -709, width: 6400, height: 2869 },
      cursor: { x: 500, y: 400 },
    }),
    getCursorPos: async () => ({ x: 500, y: 400 }),
    listWindows: async () => {
      state.listWindowsCalls += 1;
      if (overrides.listWindows) return overrides.listWindows(state);
      return { windows: state.windows };
    },
    focusWindow: async (hwnd) => {
      if (overrides.focusWindow) return overrides.focusWindow(hwnd, state);
      return { ok: true, hwnd, title: 'Focused' };
    },
    restoreWindow: async (hwnd) => {
      if (overrides.restoreWindow) return overrides.restoreWindow(hwnd, state);
      return { ok: true, hwnd, title: 'Restored' };
    },
    capture: async (params) => {
      if (overrides.capture) return overrides.capture(params, state);
      state.coreObservationId = (state.coreObservationId || 0) + 1;
      return {
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: 1280, height: 720 },
        logicalSize: { width: params.targetW || 3840, height: params.targetH || 2160 },
        targetOrigin: { x: params.originX || 0, y: params.originY || 0 },
        cursor: { x: 500, y: 400 },
        observationId: state.coreObservationId,
        sameFrameZoomAvailable: true,
      };
    },
    executeBatch: async (steps, opts) => {
      state.executeBatchCalls.push({ steps, opts });
      if (overrides.executeBatch) return overrides.executeBatch(steps, opts, state);
      return {
        ok: true,
        items: steps.map((step, index) => ({ index, outcome: 'executed', kind: step.kind })),
      };
    },
    mouseClick: async (p) => { state.clicks.push(p); return { ok: true, blocked: false }; },
    mouseMove: async () => ({ ok: true, blocked: false }),
    mouseDown: async () => ({ ok: true, blocked: false }),
    mouseUp: async () => ({ ok: true, blocked: false }),
    mouseDrag: async () => ({ ok: true, blocked: false }),
    mouseScroll: async () => ({ ok: true, blocked: false }),
    typeText: async (p) => ({ ok: true, blocked: false, mode: p.mode || 'auto', length: String(p.text || '').length }),
    keyChord: async (keys) => {
      if (overrides.keyChord) return overrides.keyChord(keys, state);
      return { ok: true, blocked: false };
    },
    holdKey: async () => ({ ok: true, blocked: false }),
    clipboardGet: async () => ({ ok: true, text: '', hasText: false, formats: [] }),
    clipboardSet: async () => ({ ok: true, blocked: false }),
    releaseAllInputs: async () => { state.releaseCalls += 1; return { ok: true }; },
    stop: async () => {
      state.stopCalls += 1;
      state.coreSessionState = 'Paused';
      return { ok: true, state: 'Paused' };
    },
    resume: async (opts = {}) => {
      state.resumeCalls.push(opts);
      if (opts?.fromHumanPanel) state.coreSessionState = 'Active';
      return { ok: Boolean(opts?.fromHumanPanel), state: state.coreSessionState };
    },
    dispose: async () => {},
  };
}

test('R1-03: cold-start SoM and zoom views retain distinct observation IDs and same-frame availability', async () => {
  const workDir = await makeTmpDir('r1-03-');
  const fallbackDrv = createR1MockDriver({
    capabilities: ['monitors', 'capture', 'cursor', 'som', 'accessibility', 'windows'],
    capture: () => ({
      imageBase64: TINY_PNG_BASE64,
      mimeType: 'image/png',
      imageSize: { width: 1280, height: 720 },
      logicalSize: { width: 3840, height: 2160 },
      targetOrigin: { x: 0, y: 0 },
      cursor: { x: 500, y: 400 },
      somDrawn: true,
      accessibility: [{ somId: 1, role: 'Button', name: 'OK', bounds: { x: 100, y: 100, width: 80, height: 30 } }],
    }),
  });
  let bridgeSourceFrame = 0;
  const rustLikeDrv = createR1MockDriver({
    capabilities: ['monitors', 'capture', 'cursor', 'executeBatch', 'click', 'move', 'key', 'type'],
    capture: (params, state) => {
      if (!params.hasCrop) {
        bridgeSourceFrame += 1;
        state.coreObservationId = bridgeSourceFrame;
      }
      return {
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: params.hasCrop ? 640 : 1280, height: params.hasCrop ? 360 : 720 },
        logicalSize: { width: 3840, height: 2160 },
        targetOrigin: { x: 0, y: 0 },
        ...(params.hasCrop ? { cropBounds: { x: params.cropX, y: params.cropY, width: params.cropW, height: params.cropH }, derivedFromSource: true } : {}),
        cursor: { x: 500, y: 400 },
        observationId: bridgeSourceFrame,
        sameFrameZoomAvailable: true,
      };
    },
  });

  const fakeBridgeBin = path.join(workDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBridgeBin, 'stub', 'utf8');
  const svc = createDiveService({
    rustBridgeFactory: () => rustLikeDrv,
    legacyDriverFactory: () => fallbackDrv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), KIKI_DIVE_BRIDGE_BIN: fakeBridgeBin },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // 1) Cold-start SoM (routes to fallback because rustLikeDrv lacks 'som'); core observation_id is still null!
    assert.equal(rustLikeDrv.state.coreObservationId, null);
    const somObs = await svc.executeTool('dive_observe', { overlay: 'som', includeAccessibility: true }, {});
    assert.equal(Boolean(somObs.isError), false);
    const somJson = JSON.parse(somObs.output[0].text);
    assert.equal(somJson.observationId, 1);
    assert.equal(somJson.sameFrameZoomAvailable, false, 'fallback Win32 SoM cannot claim bridge sameFrameZoomAvailable');

    // 2) Normal bridge capture -> bridge source frame is 1, public view ID advances to 2
    const normObs = await svc.executeTool('dive_observe', {}, {});
    const normJson = JSON.parse(normObs.output[0].text);
    assert.equal(normJson.observationId, 2);
    assert.equal(normJson.sameFrameZoomAvailable, true);

    // 3) Two derived zooms off the SAME bridge source frame (bridgeObservationId=1) get distinct monotonic public IDs (3, 4)
    const zoom1 = JSON.parse((await svc.executeTool('dive_observe', { zoom: { x: 0, y: 0, width: 500, height: 500 } }, {})).output[0].text);
    const zoom2 = JSON.parse((await svc.executeTool('dive_observe', { zoom: { x: 500, y: 500, width: 500, height: 500 } }, {})).output[0].text);
    assert.equal(zoom1.observationId, 3);
    assert.equal(zoom2.observationId, 4);

  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R1-04: dive_run matches only primary display aliases and distinguishes completed vs verified honestly', async () => {
  const workDir = await makeTmpDir('r1-04-');
  const fakeBin = path.join(workDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeBin, 'stub', 'utf8');
  const busDir = path.join(workDir, 'bus');
  const provider = await startLoopbackProvider(busDir, { targetId: 'uu:r1-run' });

  const drv = createR1MockDriver({
    capabilities: ['monitors', 'capture', 'cursor', 'windows', 'windows_list', 'windows_focus'],
    listWindows: () => ({
      windows: [{
        hwnd: '0x101',
        title: 'Pinned Tool Window',
        processName: 'tool.exe',
        processId: 4242,
        className: 'ToolWnd',
        bounds: { x: 100, y: 100, width: 600, height: 400 },
        dpi: 96,
        scaleFactor: 1,
        isMinimized: false,
        isMaximized: false,
        isForeground: false,
        isElevated: false,
      }],
    }),
  });
  let cliPayload = { completed: true, verified: true, actions_planned: 2, actions_executed: 2, summary: 'Verified' };
  const spawnedArgs = [];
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
    // 1) Primary alias (\\.\DISPLAY1 / local:monitor-0) + verified:true -> matched & verified
    const primaryAliasRun = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Check primary alias',
      targetId: '\\\\.\\DISPLAY1',
      reasoningEffort: 'xhigh',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } })).output[0].text);
    assert.equal(primaryAliasRun.observationMatchesExecutionTarget, true);
    assert.equal(primaryAliasRun.verified, true);
    assert.ok(spawnedArgs.at(-1).includes('--reasoning-effort'));
    assert.ok(spawnedArgs.at(-1).includes('xhigh'));

    // 2) Secondary monitor (local:monitor-1 & \\.\DISPLAY2) -> NOT matched, verified:false
    for (const secondaryId of ['local:monitor-1', '\\\\.\\DISPLAY2']) {
      const secRun = JSON.parse((await svc.executeTool('dive_run', {
        prompt: 'Observe secondary',
        targetId: secondaryId,
        observeAfter: true,
      }, { settings: { cliBinaryPath: fakeBin } })).output[0].text);
      assert.equal(secRun.observationMatchesExecutionTarget, false, `${secondaryId} must not match primary`);
      assert.equal(secRun.verified, false, `${secondaryId} must not be verified`);
      assert.ok(secRun.verificationWarning);
    }

    // 3) Pinned local window -> NOT matched, verified:false
    const winRun = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Observe pinned window',
      targetId: 'local:window:0x101',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } })).output[0].text);
    assert.equal(winRun.observationMatchesExecutionTarget, false);
    assert.equal(winRun.verified, false);
    assert.ok(winRun.verificationWarning);

    // 4) observeAfter: false -> observationMatchesExecutionTarget:false, verified:false
    const noObsRun = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Skip post-obs',
      observeAfter: false,
    }, { settings: { cliBinaryPath: fakeBin } })).output);
    assert.equal(noObsRun.observationMatchesExecutionTarget, false);
    assert.equal(noObsRun.verified, false);
    assert.equal(noObsRun.completed, true);

    // 5) plannedOnly (actions_planned > 0 && actions_executed === 0) -> verified:false even if receipt claims verified:true
    cliPayload = { completed: true, verified: true, actions_planned: 3, actions_executed: 0, summary: 'Dry planned' };
    const plannedRun = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Planned only',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } })).output[0].text);
    assert.equal(plannedRun.runResult.plannedOnly, true);
    assert.equal(plannedRun.verified, false);

    // 6) Plain completed:true without verified:true -> completed:true, verified:false
    cliPayload = { completed: true, summary: 'Exited 0 without verification' };
    const plainRun = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Plain completion',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } })).output[0].text);
    assert.equal(plainRun.runResult.completed, true);
    assert.equal(plainRun.verified, false);

    // 7) Remote target -> NOT matched, verified:false
    cliPayload = { completed: true, verified: true, actions_planned: 1, actions_executed: 1 };
    const remoteRun = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Observe remote',
      targetId: 'uu:r1-run',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } })).output[0].text);
    assert.equal(remoteRun.observationMatchesExecutionTarget, false);
    assert.equal(remoteRun.verified, false);
  } finally {
    await svc.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R1-06: background pinned window SoM preserves drawn 1..N numbering without foregroundWindow wipe, and reports native truncation & timeout honestly', async () => {
  const workDir = await makeTmpDir('r1-06-');
  const pinnedNodes = Array.from({ length: 18 }, (_, i) => ({
    somId: i + 1,
    role: i === 0 ? 'Button' : 'ListItem',
    name: `Item-${i + 1}`,
    hwnd: '0xE2660',
    bounds: { x: 470 + i * 10, y: 400 + i * 10, width: 60, height: 24 },
  }));
  let captureMode = 'bg-som';
  const drv = createR1MockDriver({
    capabilities: ['monitors', 'capture', 'cursor', 'som', 'accessibility', 'windows', 'windows_list', 'windows_focus'],
    listWindows: () => ({
      windows: [{
        hwnd: '0xE2660',
        title: 'Background Pinned WinForms',
        processName: 'winforms.exe',
        processId: 7777,
        className: 'WindowsForms10',
        bounds: { x: 450, y: 360, width: 510, height: 415 },
        dpi: 96,
        scaleFactor: 1,
        isMinimized: false,
        isMaximized: false,
        isForeground: false,
        isElevated: false,
      }],
    }),
    capture: (params) => {
      if (captureMode === 'bg-som') {
        return {
          imageBase64: TINY_PNG_BASE64,
          mimeType: 'image/png',
          imageSize: { width: 510, height: 415 },
          logicalSize: { width: 510, height: 415 },
          targetOrigin: { x: 450, y: 360 },
          cursor: { x: 100, y: 100 },
          foregroundWindow: {
            hwnd: '0x99999', // Completely different active foreground window!
            title: 'Other Active Window',
            bounds: { x: 0, y: 0, width: 1000, height: 800 },
          },
          somDrawn: true,
          accessibility: pinnedNodes.slice(0, params.maxAccessibilityNodes || 18),
          accessibilityTruncated: (params.maxAccessibilityNodes || 18) < 18,
          accessibilityTotalCandidates: 18,
          accessibilityStatus: 'ok',
          accessibilityScopedHwnd: '0xE2660',
        };
      }
      if (captureMode === 'cap1') {
        return {
          imageBase64: TINY_PNG_BASE64,
          mimeType: 'image/png',
          imageSize: { width: 510, height: 415 },
          logicalSize: { width: 510, height: 415 },
          targetOrigin: { x: 450, y: 360 },
          somDrawn: true,
          accessibility: [pinnedNodes[0]],
          accessibilityTruncated: true,
          accessibilityTotalCandidates: 18,
          accessibilityStatus: 'ok',
        };
      }
      return {
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: 510, height: 415 },
        logicalSize: { width: 510, height: 415 },
        targetOrigin: { x: 450, y: 360 },
        somDrawn: false,
        accessibility: [],
        accessibilityTruncated: true,
        accessibilityStatus: 'timeout',
        accessibilityError: 'UI Automation query timed out after 1500ms',
      };
    },
  });

  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {

    // 1) Background pinned window SoM keeps all 18 drawn nodes & exact 1..18 somIds despite different system foregroundWindow
    const bgSom = JSON.parse((await svc.executeTool('dive_observe', {
      targetId: 'local:window:0xE2660',
      overlay: 'som',
      includeAccessibility: true,
      maxAccessibilityNodes: 18,
    }, {})).output[0].text);
    assert.equal(bgSom.accessibility.length, 18, 'background PrintWindow SoM must keep all 18 drawn nodes');
    assert.deepEqual(bgSom.accessibility.map((n) => n.somId), Array.from({ length: 18 }, (_, i) => i + 1));
    assert.equal(bgSom.accessibilitySummary.truncated, false);

    // 2) cap=1 native truncation reports truncated:true even though array length == 1
    captureMode = 'cap1';
    const cap1Som = JSON.parse((await svc.executeTool('dive_observe', {
      targetId: 'local:window:0xE2660',
      overlay: 'som',
      includeAccessibility: true,
      maxAccessibilityNodes: 1,
    }, {})).output[0].text);
    assert.equal(cap1Som.accessibility.length, 1);
    assert.equal(cap1Som.accessibilitySummary.truncated, true, 'native cap=1 truncation must report truncated:true');

    // 3) UIA timeout surfaces status:'timeout', truncated:true, error instead of complete empty list
    captureMode = 'timeout';
    const timeoutSom = JSON.parse((await svc.executeTool('dive_observe', {
      targetId: 'local:window:0xE2660',
      overlay: 'som',
      includeAccessibility: true,
    }, {})).output[0].text);
    assert.equal(timeoutSom.accessibility.length, 0);
    assert.equal(timeoutSom.accessibilitySummary.status, 'timeout');
    assert.equal(timeoutSom.accessibilitySummary.truncated, true);
    assert.ok(timeoutSom.accessibilitySummary.error);
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R1-07: strict rust-bridge stripped window rows keep unknown fields null with metadataComplete:false instead of fabricating 0/false/96', async () => {
  const workDir = await makeTmpDir('r1-07-');
  const strictDrv = createR1MockDriver({
    capabilities: ['monitors', 'capture', 'cursor', 'windows_list', 'windows_focus'], // strict stripped bridge (no full 'windows')
    listWindows: () => ({
      windows: [{
        hwnd: '0x2048',
        title: 'Administrator: PowerShell',
        processName: 'powershell.exe',
        // bounds, processId, dpi, scaleFactor, isMinimized, isMaximized, isForeground, isElevated intentionally omitted!
      }],
    }),
    focusWindow: (hwnd) => ({
      ok: true,
      hwnd,
      title: 'Administrator: PowerShell',
      processName: 'powershell.exe',
    }),
  });
  const fakeBridgeBin = path.join(workDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBridgeBin, 'stub', 'utf8');
  const svc = createDiveService({
    rustBridgeFactory: () => strictDrv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), KIKI_DIVE_BRIDGE_BIN: fakeBridgeBin },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    const listRes = JSON.parse((await svc.executeTool('dive_windows', { action: 'list' }, {
      settings: { driverBackend: 'rust-bridge' },
    })).output);
    assert.equal(listRes.ok, true);
    assert.equal(listRes.metadataComplete, false);
    assert.equal(listRes.partialMetadata, true);
    const w = listRes.windows[0];
    assert.equal(w.hwnd, '0x2048');
    assert.equal(w.bounds, null);
    assert.equal(w.processId, null);
    assert.equal(w.dpi, null);
    assert.equal(w.scaleFactor, null);
    assert.equal(w.isMinimized, null);
    assert.equal(w.isMaximized, null);
    assert.equal(w.isForeground, null);
    assert.equal(w.isElevated, null);
    assert.equal(w.metadataComplete, false);

    const listCallsBeforeFocus = strictDrv.state.listWindowsCalls;
    const focusRes = JSON.parse((await svc.executeTool('dive_windows', { action: 'focus', hwnd: '0x2048' }, {
      settings: { driverBackend: 'rust-bridge' },
    })).output);
    assert.equal(focusRes.code, 'device_runtime_unavailable');
    assert.equal(strictDrv.state.listWindowsCalls, listCallsBeforeFocus, 'strict mode without full windows cap must not blindly re-query stripped listWindows');
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('Relaxation: REASONING_EFFORTS shared 10-level enum aligns definitions.mjs with Rust CLI', () => {
  const expected = ['off', 'none', 'xlow', 'low', 'medium', 'high', 'xhigh', '2xhigh', '3xhigh', 'max'];
  assert.deepEqual(REASONING_EFFORTS, expected);
  const diveRunDef = TOOL_DEFINITIONS.find((d) => d.name === 'dive_run');
  assert.deepEqual(diveRunDef.parameters.properties.reasoningEffort.enum, expected);
});

test('R2-4 (R1-04): dive_run sets observationMatchesExecutionTarget:false when actions_executed===0, unverified, or observeAfter fails', async () => {
  const workDir = await makeTmpDir('r2-run-');
  const fakeBin = path.join(workDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeBin, 'stub', 'utf8');
  let failCapture = false;
  let cliPayload = { completed: true, actions_planned: 1, actions_executed: 0, summary: 'Planned only' };
  const drv = createR1MockDriver({
    capture: () => {
      if (failCapture) throw new Error('capture device unavailable');
      return {
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: 1280, height: 720 },
        logicalSize: { width: 3840, height: 2160 },
        targetOrigin: { x: 0, y: 0 },
        cursor: { x: 500, y: 400 },
        observationId: 1,
        sameFrameZoomAvailable: true,
      };
    },
  });
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
    cliSpawnProcess: makeFakeCliSpawner(() => ({ code: 0, stdout: JSON.stringify(cliPayload) + '\n', stderr: '' })),
  });
  try {
    // 1) actions_executed === 0 -> observationMatchesExecutionTarget:false, verified:false
    const plannedRes = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Planned only run',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } })).output[0].text);
    assert.equal(plannedRes.observationMatchesExecutionTarget, false);
    assert.equal(plannedRes.verified, false);

    // 2) Bare completed:true without verified/actions_executed -> observationMatchesExecutionTarget:false, verified:false
    cliPayload = { completed: true, summary: 'Completed without verification' };
    const bareRes = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Bare completed run',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } })).output[0].text);
    assert.equal(bareRes.observationMatchesExecutionTarget, false);
    assert.equal(bareRes.verified, false);

    // 3) Verified run with actions_executed > 0, but observeAfter fails -> observeAfterFailed:true, observationMatchesExecutionTarget:false, verified:false
    cliPayload = { completed: true, verified: true, actions_planned: 2, actions_executed: 2, summary: 'Verified' };
    failCapture = true;
    const failedObsRes = JSON.parse((await svc.executeTool('dive_run', {
      prompt: 'Observe failure after run',
      observeAfter: true,
    }, { settings: { cliBinaryPath: fakeBin } })).output);
    assert.equal(failedObsRes.ok, true);
    assert.equal(failedObsRes.observeAfterFailed, true);
    assert.equal(failedObsRes.observedTargetId, null);
    assert.equal(failedObsRes.observationMatchesExecutionTarget, false);
    assert.equal(failedObsRes.verified, false);
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});
