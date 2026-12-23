import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { EventEmitter } from 'node:events';
import { mkdtemp, mkdir, rm, writeFile } from 'node:fs/promises';

import { createDiveService } from '../lib/dive-service.mjs';
import { REASONING_EFFORTS, definitions as TOOL_DEFINITIONS } from '../lib/definitions.mjs';
import { createCuaProviderServer as registerCuaProvider } from '../lib/provider-bus.mjs';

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

test('R1-01: local takeover preserves out-of-band human stops across all 3 sequences and keeps agent lock intact across panel state read', async () => {
  const workDir = await makeTmpDir('r1-01-');
  const drv = createR1MockDriver();
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // Sequence 1: out-of-band core stop -> agent takeover(true) -> agent takeover(false) MUST reject & never call resume
    await drv.stop();
    const seq1Lock = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: true,
      reason: 'agent pause after out-of-band stop',
    }, {});
    assert.equal(Boolean(seq1Lock.isError), false);
    assert.equal(JSON.parse(seq1Lock.output).acquiredBy, 'human', 'out-of-band stop must NOT be downgraded to agent');

    const seq1Release = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: false,
    }, {});
    assert.equal(seq1Release.isError, true, 'agent must NOT release out-of-band human stop');
    assert.equal(JSON.parse(seq1Release.output).code, 'human_takeover_active');
    assert.equal(drv.state.resumeCalls.length, 0);
    assert.equal(drv.state.coreSessionState, 'Paused');

    // Trusted human panel releases it cleanly
    const panelRelease1 = await svc.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {}, { fromHumanPanel: true });
    assert.equal(panelRelease1.ok, true);
    assert.equal(panelRelease1.takeoverActive, false);
    assert.equal(drv.state.coreSessionState, 'Active');
    assert.equal(drv.state.resumeCalls.length, 1);

    // Sequence 2: agent takeover(true) -> out-of-band core stop -> agent takeover(false) MUST reject & never call resume
    const seq2Lock = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: true,
    }, {});
    assert.equal(JSON.parse(seq2Lock.output).acquiredBy, 'agent');
    assert.equal(drv.state.coreSessionState, 'Active', 'agent pause must not stop core');

    // Independent out-of-band stop happens while agent paused
    await drv.stop();
    const seq2Release = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: false,
    }, {});
    assert.equal(seq2Release.isError, true, 'agent must NOT release after out-of-band stop');
    assert.equal(JSON.parse(seq2Release.output).code, 'human_takeover_active');
    assert.equal(drv.state.resumeCalls.length, 1, 'no extra resume call from agent');
    assert.equal(drv.state.coreSessionState, 'Paused');

    // Human panel releases again
    await svc.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {}, { fromHumanPanel: true });
    assert.equal(drv.state.coreSessionState, 'Active');

    // Sequence 3: agent takeover(true) -> panel read-only state -> agent takeover(false) MUST succeed
    const seq3Lock = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: true,
    }, {});
    assert.equal(JSON.parse(seq3Lock.output).acquiredBy, 'agent');

    const panelState = await svc.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });
    assert.equal(panelState.ok, true);
    assert.equal(panelState.takeoverActive, true);
    assert.equal(panelState.sessionState, 'active');

    const seq3Release = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: false,
    }, {});
    assert.equal(Boolean(seq3Release.isError), false, `panel state read must not hijack agent lock: ${seq3Release.output}`);
    assert.equal(JSON.parse(seq3Release.output).takeoverActive, false);
    assert.equal(drv.state.resumeCalls.length, 2, 'agent release must not invoke drv.resume');
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R1-02: remote takeover never forges fromHumanPanel=true and rejects agent release when remote panel acquires lock', async () => {
  const workDir = await makeTmpDir('r1-02-');
  const busDir = path.join(workDir, 'bus');
  const provider = await startLoopbackProvider(busDir, { targetId: 'uu:r1-lock' });
  const svc = createDiveService({
    localDriver: createR1MockDriver(),
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // 1) Agent pauses remote target locally -> provider receives ZERO fromHumanPanel calls
    const lockRes = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'uu:r1-lock',
      takeoverActive: true,
      reason: 'agent remote pause',
    }, {});
    assert.equal(Boolean(lockRes.isError), false, lockRes.output);
    assert.equal(JSON.parse(lockRes.output).acquiredBy, 'agent');
    assert.equal(provider.calls.takeover.length, 0, 'agent pause must not impersonate remote panel');

    // Remote act is blocked while agent paused
    const blockedAct = await svc.executeTool('dive_act', {
      targetId: 'uu:r1-lock',
      actions: [{ kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, {});
    assert.equal(blockedAct.isError, true);
    assert.equal(JSON.parse(blockedAct.output).code, 'human_takeover_active');

    // 2) Agent releases its own remote pause cleanly -> still ZERO fromHumanPanel calls
    const unlockRes = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'uu:r1-lock',
      takeoverActive: false,
    }, {});
    assert.equal(Boolean(unlockRes.isError), false, unlockRes.output);
    assert.equal(JSON.parse(unlockRes.output).takeoverActive, false);
    assert.equal(provider.calls.takeover.length, 0);

    // 3) Agent pauses again, then external remote human panel acquires lock -> agent release MUST fail & leave remote locked
    await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'uu:r1-lock',
      takeoverActive: true,
    }, {});
    provider.setExternalTakeover(true);

    const hijackAttempt = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'uu:r1-lock',
      takeoverActive: false,
    }, {});
    assert.equal(hijackAttempt.isError, true, 'agent must NOT release remote human panel lock');
    assert.equal(JSON.parse(hijackAttempt.output).code, 'human_takeover_active');
    assert.equal(provider.getTakeover(), true, 'remote human lock must remain active');
    assert.equal(provider.calls.takeover.length, 0, 'agent must NEVER send fromHumanPanel=true to provider');

    // 4) Trusted Dive panel releases remote lock authentically
    const panelRelease = await svc.handlePanelRequest('takeover', { targetId: 'uu:r1-lock', active: false }, {}, { fromHumanPanel: true });
    assert.equal(panelRelease.ok, true);
    assert.equal(panelRelease.takeoverActive, false);
    assert.equal(provider.getTakeover(), false);
    assert.equal(provider.calls.takeover.length, 1);
    assert.equal(provider.calls.takeover[0].fromHumanPanelHeader, true);
  } finally {
    await svc.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R1-03: cold-start SoM ID works immediately when core observation_id=null, stale IDs are rejected across normal/zoom views, and sameFrameZoomAvailable is honest', async () => {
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

    // Immediately using SoM observationId=1 while core observation_id===null MUST SUCCEED
    const actAfterSom = await svc.executeTool('dive_act', {
      observationId: somJson.observationId,
      actions: [{ kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, {});
    assert.equal(Boolean(actAfterSom.isError), false, `cold-start SoM observationId must be immediately usable: ${actAfterSom.output}`);

    // 2) Normal bridge capture -> bridge source frame is 1, public view ID advances to 2
    const normObs = await svc.executeTool('dive_observe', {}, {});
    const normJson = JSON.parse(normObs.output[0].text);
    assert.equal(normJson.observationId, 2);
    assert.equal(normJson.sameFrameZoomAvailable, true);

    // Old SoM observationId=1 MUST now be rejected as stale!
    const staleOldSom = await svc.executeTool('dive_act', {
      observationId: somJson.observationId,
      actions: [{ kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, {});
    assert.equal(staleOldSom.isError, true);
    assert.equal(JSON.parse(staleOldSom.output).code, 'stale_observation');

    // 3) Two derived zooms off the SAME bridge source frame (bridgeObservationId=1) get distinct monotonic public IDs (3, 4)
    const zoom1 = JSON.parse((await svc.executeTool('dive_observe', { zoom: { x: 0, y: 0, width: 500, height: 500 } }, {})).output[0].text);
    const zoom2 = JSON.parse((await svc.executeTool('dive_observe', { zoom: { x: 500, y: 500, width: 500, height: 500 } }, {})).output[0].text);
    assert.equal(zoom1.observationId, 3);
    assert.equal(zoom2.observationId, 4);

    // zoom1 ID is stale after zoom2
    const staleZoom1 = await svc.executeTool('dive_act', {
      observationId: zoom1.observationId,
      actions: [{ kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, {});
    assert.equal(staleZoom1.isError, true);
    assert.equal(JSON.parse(staleZoom1.output).code, 'stale_observation');

    // zoom2 ID passes AND feeds real bridge sourceObservationId=1 to executeBatch
    const freshZoom2 = await svc.executeTool('dive_act', {
      observationId: zoom2.observationId,
      actions: [{ kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, {});
    assert.equal(Boolean(freshZoom2.isError), false, freshZoom2.output);
    assert.equal(rustLikeDrv.state.executeBatchCalls.at(-1).opts.sourceObservationId, 1);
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
    // Pin a local window first
    const pinRes = await svc.executeTool('dive_windows', { action: 'focus', hwnd: '0x101', pinTarget: true }, {});
    assert.equal(Boolean(pinRes.isError), false, pinRes.output);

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

test('R1-05 & dynamic batch timeout: deterministic batch pre-validation pinpoints failed step, unindexed RPC errors report null index, serial failures preserve executed prefix, and long waits exceed 120s timeout', async () => {
  const workDir = await makeTmpDir('r1-05-');
  let rpcShouldThrowUnindexed = false;
  const drv = createR1MockDriver({
    executeBatch: async (steps) => {
      if (rpcShouldThrowUnindexed) {
        const err = new Error('transient batch RPC failure');
        err.code = 'rpc_error';
        throw err;
      }
      return { ok: true, items: steps.map((s, i) => ({ index: i, outcome: 'executed', kind: s.kind })) };
    },
  });
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    await svc.executeTool('dive_observe', {}, {});

    // 1) [wait(1ms), move(1500, 100)] -> MUST report failedActionIndex:1, failedStepIndex:1, failedAction:'move' (zero bridge calls!)
    const preValFail = await svc.executeTool('dive_act', {
      actions: [
        { kind: 'wait', durationMs: 1 },
        { kind: 'move', x: 1500, y: 100 },
      ],
      observeAfter: false,
    }, {});
    assert.equal(preValFail.isError, true);
    const preValJson = JSON.parse(preValFail.output);
    assert.equal(preValJson.code, 'invalid_params');
    assert.equal(preValJson.executed, 0);
    assert.equal(preValJson.failedActionIndex, 1);
    assert.equal(preValJson.failedStepIndex, 1);
    assert.equal(preValJson.failedAction, 'move');
    assert.equal(drv.state.executeBatchCalls.length, 0, 'pre-validation must fail before hitting executeBatch');

    // 2) Multi-step unindexed RPC error -> MUST report null indices & failedAction:'batch' (never falsely blame step 0)
    rpcShouldThrowUnindexed = true;
    const unindexedFail = await svc.executeTool('dive_act', {
      actions: [
        { kind: 'wait', durationMs: 1 },
        { kind: 'move', x: 500, y: 500 },
      ],
      observeAfter: false,
    }, {});
    assert.equal(unindexedFail.isError, true);
    const unindexedJson = JSON.parse(unindexedFail.output);
    assert.equal(unindexedJson.failedActionIndex, null);
    assert.equal(unindexedJson.failedStepIndex, null);
    assert.equal(unindexedJson.failedAction, 'batch');
    rpcShouldThrowUnindexed = false;

    // 3) Dynamic batch timeout relaxation: 16 x 10s waits -> timeoutMs > 120_000 (no 120s hard cap)
    const longBatchRes = await svc.executeTool('dive_act', {
      actions: Array.from({ length: 16 }, () => ({ kind: 'wait', durationMs: 10_000 })),
      observeAfter: false,
    }, {});
    assert.equal(Boolean(longBatchRes.isError), false, longBatchRes.output);
    assert.ok(drv.state.executeBatchCalls.at(-1).opts.timeoutMs > 120_000, 'batch timeout must scale past 120s');

    // 4) Serial path: [wait(1ms), { kind: 'move' }] (missing x/y) -> preserves executed:1 & failedActionIndex:1
    const serialSvc = createDiveService({
      localDriver: createR1MockDriver({
        capabilities: ['monitors', 'capture', 'cursor', 'click', 'move', 'key', 'type'], // no executeBatch -> serial
      }),
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
      dataDir: path.join(workDir, 'state-serial'),
    });
    try {
      const serialFail = await serialSvc.executeTool('dive_act', {
        actions: [
          { kind: 'wait', durationMs: 1 },
          { kind: 'move' },
        ],
        observeAfter: false,
      }, {});
      assert.equal(serialFail.isError, true);
      const serialJson = JSON.parse(serialFail.output);
      assert.equal(serialJson.code, 'invalid_params');
      assert.equal(serialJson.executed, 1);
      assert.equal(serialJson.results.length, 1);
      assert.equal(serialJson.results[0].kind, 'wait');
      assert.equal(serialJson.failedActionIndex, 1);
      assert.equal(serialJson.failedStepIndex, 1);
      assert.equal(serialJson.failedAction, 'move');
    } finally {
      await serialSvc.dispose();
    }
  } finally {
    await svc.dispose();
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
    await svc.executeTool('dive_windows', { action: 'focus', hwnd: '0xE2660', pinTarget: true }, {});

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
    assert.equal(focusRes.ok, true);
    assert.equal(focusRes.metadataComplete, false);
    assert.equal(focusRes.window.isElevated, null);
    assert.equal(focusRes.window.isMinimized, null);
    assert.equal(focusRes.window.dpi, null);
    assert.equal(strictDrv.state.listWindowsCalls, listCallsBeforeFocus, 'strict mode without full windows cap must not blindly re-query stripped listWindows');
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R1-08: remote observe native screenshotId is forwarded to /v1/act when guard is requested, and never forged when absent', async () => {
  const workDir = await makeTmpDir('r1-08-');
  const busDir = path.join(workDir, 'bus');
  let providerAcceptsShot = 'remote-shot-r1';
  const pWithShot = await startLoopbackProvider(busDir, {
    providerId: 'r1-shot-provider',
    targetId: 'uu:r1-shot',
    nativeScreenshotId: 'remote-shot-r1',
    onAct: (body) => {
      if (body.screenshotId && body.screenshotId !== providerAcceptsShot) {
        return {
          ok: false,
          code: 'stale_observation',
          message: 'Remote window origin moved since screenshotId was captured.',
        };
      }
      return null;
    },
  });
  const pNoShot = await startLoopbackProvider(busDir, {
    providerId: 'r1-noshot-provider',
    targetId: 'uu:r1-noshot',
    nativeScreenshotId: null,
  });
  const svc = createDiveService({
    localDriver: createR1MockDriver(),
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // 1) Observe remote target that returns native screenshotId
    const obs = JSON.parse((await svc.executeTool('dive_observe', { targetId: 'uu:r1-shot' }, {})).output[0].text);
    assert.equal(obs.screenshotId, 'remote-shot-r1');

    // 2) Unguarded dive_act omits screenshotId on /v1/act
    await svc.executeTool('dive_act', {
      targetId: 'uu:r1-shot',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(pWithShot.calls.act.at(-1).screenshotId, undefined);

    // 3) Guarded dive_act forwards native screenshotId to /v1/act
    const guardedOk = await svc.executeTool('dive_act', {
      targetId: 'uu:r1-shot',
      screenshotId: 'remote-shot-r1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(Boolean(guardedOk.isError), false, guardedOk.output);
    assert.equal(pWithShot.calls.act.at(-1).screenshotId, 'remote-shot-r1');

    // 4) Same-size remote window move detected by remote provider via forwarded screenshotId
    providerAcceptsShot = 'remote-shot-r2';
    const remoteRejected = await svc.executeTool('dive_act', {
      targetId: 'uu:r1-shot',
      screenshotId: 'remote-shot-r1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(remoteRejected.isError, true);
    assert.equal(JSON.parse(remoteRejected.output).code, 'stale_observation');

    // 5) Provider WITHOUT native screenshotId: guarded dive_act checks Dive ledger locally but NEVER forges synthetic sequence on /v1/act
    const noShotObs = JSON.parse((await svc.executeTool('dive_observe', { targetId: 'uu:r1-noshot' }, {})).output[0].text);
    const noShotAct = await svc.executeTool('dive_act', {
      targetId: 'uu:r1-noshot',
      observationId: noShotObs.observationId,
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(Boolean(noShotAct.isError), false, noShotAct.output);
    assert.equal(pNoShot.calls.act.at(-1).screenshotId, undefined, 'synthetic observationId must never be forged as provider screenshotId');
  } finally {
    await svc.dispose();
    await pWithShot.close();
    await pNoShot.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R1-09: lastPoint and preview action events fire only for truly executed coordinate actions (DryRun silent, [click, wait] keeps click kind, partial failure publishes executed prefix)', async () => {
  const workDir = await makeTmpDir('r1-09-');
  const busDir = path.join(workDir, 'bus');
  const provider = await startLoopbackProvider(busDir, {
    providerId: 'r1-dry-remote',
    targetId: 'uu:r1-dry',
    onAct: () => ({
      ok: true,
      dryRun: true,
      executed: 0,
      planned: 1,
      results: [{ kind: 'click', ok: true, outcome: 'planned' }],
    }),
  });

  let batchMode = 'dryrun';
  const drv = createR1MockDriver({
    executeBatch: async (steps) => {
      if (batchMode === 'dryrun') {
        return { ok: true, items: steps.map((s, i) => ({ index: i, outcome: 'planned', kind: s.kind })) };
      }
      if (batchMode === 'click_wait') {
        return { ok: true, items: steps.map((s, i) => ({ index: i, outcome: 'executed', kind: s.kind })) };
      }
      // partial failure: click executed, key failed
      return {
        ok: true,
        items: [
          { index: 0, outcome: 'executed', kind: 'click' },
          { index: 1, outcome: 'failed', kind: 'key', code: 'invalid_input', detail: 'Unsupported key' },
        ],
      };
    },
  });

  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
  });
  const previewEvents = [];
  const abortCtrl = new AbortController();
  let stream = null;
  try {
    stream = await svc.openPanelStream('screen', { targetId: 'local:primary', fps: 1 }, {
      signal: abortCtrl.signal,
      sendText: (msg) => {
        const parsed = typeof msg === 'string' ? JSON.parse(msg) : msg;
        if (parsed?.type === 'action') previewEvents.push(parsed);
      },
      sendBinary: () => {},
    }, {});
    await svc.executeTool('dive_observe', {}, {});

    // 1) Local DryRun batch -> lastPoint:null, ZERO preview action events
    previewEvents.length = 0;
    const dryRes = JSON.parse((await svc.executeTool('dive_act', {
      actions: [{ kind: 'click', x: 400, y: 300 }],
      observeAfter: false,
    }, {})).output);
    assert.equal(dryRes.executed, 0);
    assert.equal(dryRes.planned, 1);
    assert.equal(dryRes.dryRun, true);
    assert.equal(dryRes.lastPoint, null);
    assert.equal(previewEvents.length, 0, 'DryRun must not emit preview action crosshair');

    // 2) Remote DryRun -> lastPoint:null, ZERO preview action events
    const remoteDry = JSON.parse((await svc.executeTool('dive_act', {
      targetId: 'uu:r1-dry',
      actions: [{ kind: 'click', x: 400, y: 300 }],
      observeAfter: false,
    }, {})).output);
    assert.equal(remoteDry.executed, 0);
    assert.equal(remoteDry.lastPoint, null);
    assert.equal(previewEvents.length, 0, 'Remote DryRun must not emit preview action crosshair');

    // 3) [click, wait] -> lastPoint populated AND preview lastAction.kind === 'click' (not 'wait')
    batchMode = 'click_wait';
    previewEvents.length = 0;
    const cwRes = JSON.parse((await svc.executeTool('dive_act', {
      actions: [
        { kind: 'click', x: 400, y: 300 },
        { kind: 'wait', durationMs: 1 },
      ],
      observeAfter: false,
    }, {})).output);
    assert.equal(cwRes.executed, 2);
    assert.ok(cwRes.lastPoint);
    assert.equal(previewEvents.length, 1);
    assert.equal(previewEvents[0].lastAction.kind, 'click');

    // 4) Partial failure [click, key(fail)] -> failure payload keeps executed click lastPoint AND emits preview event!
    batchMode = 'partial_fail';
    previewEvents.length = 0;
    const partialFail = await svc.executeTool('dive_act', {
      actions: [
        { kind: 'click', x: 600, y: 500 },
        { kind: 'key', key: 'INVALID_KEY_R1' },
      ],
      observeAfter: false,
    }, {});
    assert.equal(partialFail.isError, true);
    const partialJson = JSON.parse(partialFail.output);
    assert.equal(partialJson.executed, 1);
    assert.ok(partialJson.lastPoint, 'partial failure must report lastPoint of executed click');
    assert.equal(partialJson.lastPoint.normX, 600);
    assert.equal(partialJson.lastPoint.normY, 500);
    assert.equal(previewEvents.length, 1, 'partial failure must publish executed click crosshair to preview');
    assert.equal(previewEvents[0].lastAction.kind, 'click');
    assert.equal(previewEvents[0].lastAction.normX, 600);
  } finally {
    abortCtrl.abort();
    stream?.onClose?.();
    await svc.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('Relaxation: REASONING_EFFORTS shared 10-level enum aligns definitions.mjs with Rust CLI', () => {
  const expected = ['off', 'none', 'xlow', 'low', 'medium', 'high', 'xhigh', '2xhigh', '3xhigh', 'max'];
  assert.deepEqual(REASONING_EFFORTS, expected);
  const diveRunDef = TOOL_DEFINITIONS.find((d) => d.name === 'dive_run');
  assert.deepEqual(diveRunDef.parameters.properties.reasoningEffort.enum, expected);
});

test('R2-1 (R1-01/R1-02): human Preview interaction during agent pause upgrades both local and remote locks to authoritative human takeover', async () => {
  const workDir = await makeTmpDir('r2-handoff-');
  const busDir = path.join(workDir, 'bus');
  let remoteTakeoverActive = false;
  const remoteTakeoverCalls = [];
  const provider = await registerCuaProvider({
    busDir,
    providerId: 'r2-handoff-provider',
    displayName: 'R2 Handoff Remote',
    humanPanelToken: 'r2-handoff-panel-token-0123456789',
    handlers: {
      async listTargets() {
        return [{
          id: 'uu:r2-handoff',
          kind: 'remote-desktop',
          label: 'R2 Handoff Desktop',
          platform: 'win32',
          online: true,
          takeoverActive: remoteTakeoverActive,
          controlledBy: remoteTakeoverActive ? 'human' : 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['observe', 'act', 'takeover', 'click', 'wait'],
        }];
      },
      async takeover(body, reqCtx) {
        remoteTakeoverCalls.push({ body, fromHumanPanel: Boolean(reqCtx?.fromHumanPanel) });
        remoteTakeoverActive = Boolean(body.active);
        return { ok: true, targetId: body.targetId, takeoverActive: remoteTakeoverActive, controlledBy: remoteTakeoverActive ? 'human' : 'agent' };
      },
      async act(body) {
        return {
          ok: true,
          executed: Array.isArray(body.actions) ? body.actions.length : 0,
          results: (body.actions || []).map((a) => ({ kind: a.kind, ok: true, outcome: 'executed' })),
        };
      },
    },
  });

  const drv = createR1MockDriver();
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // 1) Local: agent pause -> user clicks in Preview -> upgrades to human lock + stops core -> agent cannot release
    const localLock = JSON.parse((await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: true,
      reason: 'agent local pause',
    }, {})).output);
    assert.equal(localLock.acquiredBy, 'agent');
    assert.equal(drv.state.stopCalls, 0);

    const localPanelClick = await svc.handlePanelRequest(
      'action',
      { targetId: 'local:primary', kind: 'click', normX: 500, normY: 500 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(localPanelClick.ok, true, JSON.stringify(localPanelClick));
    assert.equal(drv.state.stopCalls, 1, 'Preview click during agent pause must stop core and upgrade to human lock');

    const localAgentRelease = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: false,
    }, {});
    assert.equal(localAgentRelease.isError, true, 'agent must NOT release lock after user interacted in Preview');
    assert.equal(JSON.parse(localAgentRelease.output).code, 'human_takeover_active');

    // 2) Remote: agent pause -> user clicks in Preview -> sends real panel takeover to provider -> agent cannot release
    const remoteLock = JSON.parse((await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'uu:r2-handoff',
      takeoverActive: true,
      reason: 'agent remote pause',
    }, {})).output);
    assert.equal(remoteLock.acquiredBy, 'agent');
    assert.equal(remoteTakeoverCalls.length, 0);

    const remotePanelClick = await svc.handlePanelRequest(
      'action',
      { targetId: 'uu:r2-handoff', kind: 'click', normX: 400, normY: 300 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(remotePanelClick.ok, true, JSON.stringify(remotePanelClick));
    assert.equal(remoteTakeoverCalls.length, 1, 'Preview click on agent-paused remote target must send panel takeover');
    assert.equal(remoteTakeoverCalls[0].fromHumanPanel, true);
    assert.equal(remoteTakeoverActive, true);

    const remoteAgentRelease = await svc.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'uu:r2-handoff',
      takeoverActive: false,
    }, {});
    assert.equal(remoteAgentRelease.isError, true, 'agent must NOT release remote lock after user interacted in Preview');
    assert.equal(JSON.parse(remoteAgentRelease.output).code, 'human_takeover_active');
    assert.equal(remoteTakeoverActive, true);
  } finally {
    await svc.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R2-2 (R1-03): out-of-band core generation change invalidates prior public screenshotId so stale guard fails closed', async () => {
  const workDir = await makeTmpDir('r2-gen-');
  const drv = createR1MockDriver();
  drv.getReadyInfo = () => ({
    capabilities: drv.state.capabilities,
    mode: 'ipc',
    session: {
      state: drv.state.coreSessionState,
      generation_id: drv.state.generationId,
      execution_epoch: drv.state.executionEpoch,
      observation_id: drv.state.coreObservationId,
    },
  });
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // 1) Observe in generation 1 (bridge observation_id=1, public screenshotId='1')
    const obs = JSON.parse((await svc.executeTool('dive_observe', {}, {})).output[0].text);
    assert.equal(obs.screenshotId, '1');
    assert.equal(drv.state.coreObservationId, 1);

    // 2) Simulate another client stopping & resuming core out-of-band: generation 1 -> 2, observation_id -> null
    drv.state.generationId = 2;
    drv.state.executionEpoch = 2;
    drv.state.coreObservationId = null;

    // 3) Reusing old screenshotId='1' MUST fail closed with stale_observation
    const staleRes = await svc.executeTool('dive_act', {
      screenshotId: obs.screenshotId,
      actions: [{ kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, {});
    assert.equal(staleRes.isError, true, 'old screenshotId must fail after out-of-band generation change');
    const staleJson = JSON.parse(staleRes.output);
    assert.equal(staleJson.code, 'stale_observation');
    assert.equal(staleJson.expectedObservationId, null);
    assert.equal(staleJson.executed, 0);
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R2-3 (R1-09 & R1-08): panel DryRun emits zero action events, remote 409/502 preserve executed prefix & preview, and 409 capture_geometry_mismatch does not fabricate takeoverActive:true', async () => {
  const workDir = await makeTmpDir('r2-prefix-');
  const busDir = path.join(workDir, 'bus');
  let remoteMode = '409_partial';
  const token = 'r2-prefix-provider-token-0123456789';
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    res.setHeader('content-type', 'application/json');
    if (req.url === '/v1/targets' && req.method === 'GET') {
      res.end(JSON.stringify({
        ok: true,
        targets: [{
          id: 'uu:r2-prefix',
          label: 'R2 Prefix Remote',
          kind: 'remote-desktop',
          online: true,
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['observe', 'act', 'takeover', 'click', 'wait'],
          takeoverActive: false,
          controlledBy: 'agent',
        }],
      }));
      return;
    }
    if (req.url === '/v1/observe' && req.method === 'POST') {
      res.end(JSON.stringify({
        ok: true,
        imageBase64: TINY_PNG_BASE64,
        mimeType: 'image/png',
        imageSize: { width: 1280, height: 720 },
        logicalSize: { width: 1280, height: 720 },
        screenshotId: 'r2-native-shot',
        takeoverActive: false,
        controlledBy: 'agent',
      }));
      return;
    }
    if (req.url === '/v1/takeover' && req.method === 'POST') {
      res.end(JSON.stringify({ ok: true, targetId: 'uu:r2-prefix', takeoverActive: true, controlledBy: 'human' }));
      return;
    }
    if (req.url === '/v1/act' && req.method === 'POST') {
      if (remoteMode === '409_partial') {
        res.statusCode = 409;
        res.end(JSON.stringify({
          ok: false,
          code: 'human_takeover_active',
          message: 'Human took over after click',
          executed: 1,
          results: [{ kind: 'click', ok: true, outcome: 'executed' }],
          lastPoint: { normX: 500, normY: 400 },
        }));
        return;
      }
      if (remoteMode === '502_partial') {
        res.statusCode = 502;
        res.end(JSON.stringify({
          ok: false,
          code: 'remote_transport_interrupted',
          message: 'Transport dropped mid-batch',
          effect: 'partial',
          replaySuppressed: true,
          executed: 1,
          results: [{ kind: 'click', ok: true, outcome: 'executed' }],
          lastPoint: { normX: 350, normY: 250 },
        }));
        return;
      }
      if (remoteMode === '409_geom') {
        res.statusCode = 409;
        res.end(JSON.stringify({
          ok: false,
          code: 'capture_geometry_mismatch',
          message: 'Remote window origin moved; call dive_observe again.',
        }));
        return;
      }
      res.end(JSON.stringify({ ok: true, executed: 0, planned: 1, dryRun: true, results: [{ kind: 'click', ok: true, outcome: 'planned' }] }));
      return;
    }
    res.statusCode = 404;
    res.end(JSON.stringify({ ok: false }));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  await mkdir(busDir, { recursive: true });
  await writeFile(path.join(busDir, 'r2-prefix-provider.json'), JSON.stringify({
    protocol: 'kiki.cua.provider.v1',
    providerId: 'r2-prefix-provider',
    displayName: 'R2 Prefix Remote',
    endpoint: `http://127.0.0.1:${port}`,
    authToken: token,
    humanPanelToken: 'r2-prefix-panel-token-0123456789abcdef',
    pid: process.pid,
    updatedAtMs: Date.now(),
  }), 'utf8');

  const drv = createR1MockDriver();
  drv.mouseClick = async () => ({ ok: true, blocked: false, outcome: { status: 'planned' } });
  const svc = createDiveService({
    localDriver: drv,
    env: { KIKI_CUA_BUS_DIR: busDir },
    dataDir: path.join(workDir, 'state'),
  });
  const previewEvents = [];
  const abortCtrl = new AbortController();
  let stream = null;
  try {
    stream = await svc.openPanelStream('screen', { targetId: 'local:primary', fps: 1 }, {
      signal: abortCtrl.signal,
      sendText: (msg) => {
        const parsed = typeof msg === 'string' ? JSON.parse(msg) : msg;
        if (parsed?.type === 'action') previewEvents.push(parsed);
      },
      sendBinary: () => {},
    }, {});

    // 1) Local panel DryRun (planned) -> lastAction:null & ZERO preview action events
    previewEvents.length = 0;
    const panelDry = await svc.handlePanelRequest(
      'action',
      { targetId: 'local:primary', kind: 'click', normX: 500, normY: 500 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(panelDry.ok, true);
    assert.equal(panelDry.dryRun, true);
    assert.equal(panelDry.executed, 0);
    assert.equal(panelDry.planned, 1);
    assert.equal(panelDry.lastAction, null);
    assert.equal(previewEvents.length, 0, 'panel DryRun must not broadcast preview crosshair');

    // 2) Remote 409 capture_geometry_mismatch -> MUST NOT fabricate takeoverActive:true
    const obs = JSON.parse((await svc.executeTool('dive_observe', { targetId: 'uu:r2-prefix' }, {})).output[0].text);
    remoteMode = '409_geom';
    const geomFail = await svc.executeTool('dive_act', {
      targetId: 'uu:r2-prefix',
      screenshotId: obs.screenshotId,
      actions: [{ kind: 'click', x: 500, y: 400 }],
      observeAfter: false,
    }, {});
    assert.equal(geomFail.isError, true);
    const geomJson = JSON.parse(geomFail.output);
    assert.equal(geomJson.code, 'capture_geometry_mismatch');
    assert.equal(geomJson.takeoverActive, undefined, '409 geometry conflict must not fabricate takeoverActive:true');

    // 3) Remote 502 partial failure -> preserves effect, replaySuppressed, executed, results, lastPoint AND emits preview event
    remoteMode = '502_partial';
    previewEvents.length = 0;
    const fail502 = await svc.executeTool('dive_act', {
      targetId: 'uu:r2-prefix',
      actions: [{ kind: 'click', x: 350, y: 250 }, { kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, {});
    assert.equal(fail502.isError, true);
    const json502 = JSON.parse(fail502.output);
    assert.equal(json502.httpStatus, 502);
    assert.equal(json502.effect, 'partial');
    assert.equal(json502.replaySuppressed, true);
    assert.equal(json502.executed, 1);
    assert.equal(json502.results.length, 1);
    assert.equal(json502.lastPoint.normX, 350);
    assert.equal(previewEvents.length, 1, '502 partial failure with executed click must broadcast preview crosshair');
    assert.equal(previewEvents[0].lastAction.kind, 'click');
    assert.equal(previewEvents[0].lastAction.normX, 350);

    // 4) Remote 409 human_takeover_active with executed prefix -> preserves executed/results/lastPoint AND emits preview event
    remoteMode = '409_partial';
    previewEvents.length = 0;
    const fail409 = await svc.executeTool('dive_act', {
      targetId: 'uu:r2-prefix',
      actions: [{ kind: 'click', x: 500, y: 400 }, { kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, {});
    assert.equal(fail409.isError, true);
    const json409 = JSON.parse(fail409.output);
    assert.equal(json409.code, 'human_takeover_active');
    assert.equal(json409.executed, 1);
    assert.equal(json409.results.length, 1);
    assert.equal(json409.lastPoint.normX, 500);
    assert.equal(previewEvents.length, 1, '409 partial takeover with executed click must broadcast preview crosshair');
    assert.equal(previewEvents[0].lastAction.kind, 'click');
  } finally {
    abortCtrl.abort();
    stream?.onClose?.();
    await svc.dispose();
    await new Promise((resolve) => {
      server.closeAllConnections?.();
      server.close(resolve);
    });
    await rm(workDir, { recursive: true, force: true });
  }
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
