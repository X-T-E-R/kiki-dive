import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

import {
  __FAST_PANEL_BOOT_V2__,
  activate,
  deactivate,
  handlePanelRequest,
  openPanelStream,
  register,
  slots,
} from '../entry.mjs';
import { computeScaledDimensions } from '../lib/coordinates.mjs';
import {
  DIVE_SETTINGS_SCHEMA,
  definitions,
  normalizeDiveSettings,
} from '../lib/definitions.mjs';
import {
  buildDiveCliArgs,
  parseDiveCliJsonOutput,
  probeDiveCliBinary,
  runDiveCli,
} from '../lib/dive-cli.mjs';
import { createDiveService } from '../lib/dive-service.mjs';
import {
  createSyntheticSurfacePng,
  cropAndScaleRgba,
  decodePngToRgba,
  encodeRgbaPng,
  isValidPngBuffer,
} from '../lib/png-utils.mjs';
import {
  createCuaProviderServer,
  resolveCuaProviderBusDir,
} from '../lib/provider-bus.mjs';
import {
  createRustBridge,
  probeRustBridgeBinary,
  resolveRustBridgeBinaryPath,
} from '../lib/rust-bridge.mjs';
import { createDiveSlotHandlers } from '../lib/slots.mjs';

const pluginRoot = fileURLToPath(new URL('../', import.meta.url));
const kikiPluginsRoot = path.resolve(pluginRoot, '../../..');
const hasKikiPluginsScripts = existsSync(path.join(kikiPluginsRoot, 'scripts', 'validate-registration.mjs'));
const tempBaseDir = hasKikiPluginsScripts
  ? path.join(kikiPluginsRoot, '.tmp', 'kiki-dive-test')
  : path.join(os.tmpdir(), 'kiki-dive-test');

async function makeIsolatedTmpDir(prefix) {
  await mkdir(tempBaseDir, { recursive: true });
  return mkdtemp(path.join(tempBaseDir, `${prefix}-`));
}

function createTestDriver({ withStop = true } = {}) {
  let cursor = { x: 200, y: 200 };
  let clipboardText = '';
  let releasedCount = 0;
  let stopCalls = 0;
  let resumeCalls = 0;
  let clickCalls = 0;
  const fullPng = createSyntheticSurfacePng(1920, 1080, { x: 960, y: 540, radius: 18 });
  const decodedFull = decodePngToRgba(fullPng);

  const driver = {
    get state() {
      return { cursor, releasedCount, stopCalls, resumeCalls, clickCalls };
    },
    setPhysicalCursor(x, y) {
      cursor = { x, y };
    },
    async listMonitors() {
      return {
        monitors: [
          {
            index: 0,
            id: 'local:monitor-0',
            deviceName: 'DISPLAY1',
            primary: true,
            bounds: { x: 0, y: 0, width: 1920, height: 1080 },
            workArea: { x: 0, y: 0, width: 1920, height: 1040 },
            dpiX: 144,
            dpiY: 144,
            scaleFactor: 1.5,
          },
        ],
        virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
        cursor,
        selfElevated: false,
      };
    },
    async getCursorPos() {
      return { ...cursor };
    },
    async listWindows(query = '') {
      const all = [
        {
          hwnd: '0x1042A',
          windowId: '0x1042A',
          title: 'Kiki Dive Workbench',
          processName: 'kiki-workbench',
          pid: 4242,
          dpi: 144,
          scaleFactor: 1.5,
          elevated: false,
          bounds: { x: 120, y: 80, width: 1280, height: 800 },
        },
      ];
      const q = String(query || '').trim().toLowerCase();
      return {
        windows: q
          ? all.filter((w) => w.title.toLowerCase().includes(q) || w.processName.toLowerCase().includes(q))
          : all,
      };
    },
    async focusWindow(hwnd) {
      return {
        hwnd,
        windowId: hwnd,
        title: 'Kiki Dive Workbench',
        processName: 'kiki-workbench',
        bounds: { x: 120, y: 80, width: 1280, height: 800 },
        scaleFactor: 1.5,
        dpi: 144,
      };
    },
    async restoreWindow(hwnd) {
      return {
        hwnd,
        windowId: hwnd,
        title: 'Kiki Dive Workbench',
        processName: 'kiki-workbench',
        bounds: { x: 120, y: 80, width: 1280, height: 800 },
        scaleFactor: 1.5,
        dpi: 144,
      };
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
        foregroundWindow: { hwnd: '0x1042A', title: 'Kiki Dive Workbench', processName: 'kiki-workbench' },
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
      return { text: clipboardText };
    },
    async clipboardSet(text) {
      clipboardText = String(text ?? '');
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
  return driver;
}

async function createMockBridgeFixture() {
  const workDir = await makeIsolatedTmpDir('rust-bridge');
  const scriptPath = path.join(workDir, 'mock-bridge.mjs');
  const logPath = path.join(workDir, 'bridge-log.jsonl');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeBinaryPath = path.join(
    binDir,
    process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge',
  );
  await writeFile(fakeBinaryPath, '', 'utf8');

  const pngBase64 = createSyntheticSurfacePng(320, 180, { x: 160, y: 90, radius: 10 }).toString('base64');
  const script = `import { appendFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

const logPath = ${JSON.stringify(logPath)};
const pngBase64 = ${JSON.stringify(pngBase64)};
function log(entry) { appendFileSync(logPath, JSON.stringify(entry) + '\\n'); }
function send(obj) { process.stdout.write(JSON.stringify(obj) + '\\n'); }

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
    case 'capture':
      result = {
        imageBase64: pngBase64,
        mimeType: 'image/png',
        imageSize: { width: 320, height: 180 },
        logicalSize: { width: 1920, height: 1080 },
        targetOrigin: { x: 0, y: 0 },
        cropBounds: null,
        cursor: { x: 200, y: 200 },
        foregroundWindow: { hwnd: '0x100', title: 'Bridge Window', processName: 'bridge' },
        accessibility: [],
      };
      break;
    case 'releaseAll':
    case 'stop':
    case 'resume':
      result = { ok: true };
      break;
    default:
      result = { ok: true };
  }
  send({ jsonrpc: '2.0', id: msg.id, result });
});
`;
  await writeFile(scriptPath, script, 'utf8');
  return { workDir, binDir, scriptPath, logPath, fakeBinaryPath };
}

test('manifest, sync-manifest --check, 6-tool compact surface, settings defaults, and registration invariants', async () => {
  const syncCheck = spawnSync(
    process.execPath,
    [path.join(pluginRoot, 'scripts/sync-manifest.mjs'), '--check'],
    { encoding: 'utf8' },
  );
  assert.equal(syncCheck.status, 0, syncCheck.stderr || syncCheck.stdout);

  const manifest = JSON.parse(await readFile(path.join(pluginRoot, 'kimi.plugin.json'), 'utf8'));
  assert.equal(manifest.name, 'kiki-dive');
  assert.equal(manifest.version, '0.1.0');
  assert.equal(manifest.license, 'MIT');
  assert.equal(manifest.icon, './icon.svg');
  assert.deepEqual(manifest.skills, ['./skills']);
  assert.equal(__FAST_PANEL_BOOT_V2__, true);

  assert.equal(manifest.interface.displayName, 'Kiki Dive');
  assert.equal(manifest.interface.localization['zh-CN'].displayName, 'Kiki Dive 桌面与跨端操控');
  assert.match(manifest.systemPrompt, /plugin__kiki_dive__/);

  const xk = manifest['x-kiki'];
  assert.deepEqual(xk.slots, ['E5:prompt-context', 'E12:server-gui-slots']);
  assert.deepEqual(xk.panels, [
    { schemaVersion: 1, id: 'preview', label: 'Dive Preview', slot: 'workspace', icon: 'panel', path: './panel.html' },
  ]);
  for (const bin of ['cua-kiki-bridge', 'kikidive', 'rust-cua', 'adb', 'ssh', 'uuyc-cli', 'v42', 'powershell.exe', 'pwsh', 'osascript', 'xdotool', 'ydotool', 'grim']) {
    assert.ok(xk.permissions.exec.includes(bin), `permissions.exec missing ${bin}`);
  }

  assert.deepEqual(xk.settings, DIVE_SETTINGS_SCHEMA);
  assert.deepEqual(xk.tools, definitions);

  // Strictly 6 tools: 3 inline, 3 deferred, zero overlap with cua_*
  assert.equal(definitions.length, 6);
  assert.deepEqual(
    definitions.map((t) => [t.name, t.disclosure]),
    [
      ['dive_targets', 'inline'],
      ['dive_observe', 'inline'],
      ['dive_act', 'inline'],
      ['dive_windows', 'deferred'],
      ['dive_run', 'deferred'],
      ['dive_control', 'deferred'],
    ],
  );

  // Settings defaults
  const defaults = normalizeDiveSettings({});
  assert.equal(defaults.driverBackend, 'auto');
  assert.equal(defaults.bridgeBinaryPath, '');
  assert.equal(defaults.cliBinaryPath, '');
  assert.equal(defaults.defaultMaxWidth, 1280);
  assert.equal(defaults.operationMode, 'preferred');
  assert.equal(defaults.autoYield, false);
  assert.equal(defaults.takeoverThresholdPx, 0);
  assert.equal(defaults.effectiveTakeoverThresholdPx, 0);

  if (hasKikiPluginsScripts) {
    const { validateRegistration } = await import(pathToFileURL(path.join(kikiPluginsRoot, 'scripts', 'validate-registration.mjs')).href);
    const { packageFiles } = await import(pathToFileURL(path.join(kikiPluginsRoot, 'scripts', 'package-files.mjs')).href);
    await validateRegistration(manifest, register);
    const files = await packageFiles(pluginRoot);
    for (const expected of [
      'kimi.plugin.json',
      'entry.mjs',
      'panel.html',
      'icon.svg',
      'README.md',
      'LICENSE',
      'skills/kiki-dive/SKILL.md',
      'lib/definitions.mjs',
      'lib/dive-cli.mjs',
      'lib/dive-service.mjs',
      'lib/rust-bridge.mjs',
      'lib/provider-bus.mjs',
      'lib/slots.mjs',
    ]) {
      assert.ok(files.includes(expected), `packageFiles missing ${expected}`);
    }
  }

  assert.equal(typeof activate, 'function');
  assert.equal(typeof deactivate, 'function');
  assert.equal(typeof handlePanelRequest, 'function');
  assert.equal(typeof openPanelStream, 'function');
  assert.equal(typeof slots['E5:prompt-context'], 'function');
  assert.equal(slots['E8:tool-pipeline'], undefined);
  assert.equal(typeof slots['E12:server-gui-slots'], 'function');
});

test('Rust bridge binary probing priority (setting > env > PATH > home > repo), auto Rust-first selection, graceful bundled fallback, and strict rust-bridge error', async () => {
  const fixture = await createMockBridgeFixture();
  try {
    const binName = process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge';
    const envBin = path.join(fixture.workDir, 'env-bridge');
    await writeFile(envBin, '', 'utf8');

    const fakeHome = path.join(fixture.workDir, 'home');
    const homeBin = path.join(fakeHome, '.kikidive', 'bin', binName);
    await mkdir(path.dirname(homeBin), { recursive: true });
    await writeFile(homeBin, '', 'utf8');

    const emptyHome = path.join(fixture.workDir, 'empty-home');
    const emptyRepo = path.join(fixture.workDir, 'empty-repo');

    // Priority: explicit > env > PATH > ~/.kikidive/bin
    assert.equal(
      probeRustBridgeBinary({
        binaryPath: fixture.fakeBinaryPath,
        env: { KIKI_DIVE_BRIDGE_BIN: envBin, PATH: fixture.binDir },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }).source,
      'setting',
    );
    assert.equal(
      resolveRustBridgeBinaryPath({
        binaryPath: '',
        env: { KIKI_DIVE_BRIDGE_BIN: envBin, PATH: fixture.binDir },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }),
      envBin,
    );
    assert.equal(
      probeRustBridgeBinary({
        binaryPath: '',
        env: { PATH: fixture.binDir },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }).source,
      'path',
    );
    assert.equal(
      probeRustBridgeBinary({
        binaryPath: '',
        env: { PATH: '' },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }).path,
      homeBin,
    );

    // 1) driverBackend="auto" with cua-kiki-bridge on PATH -> automatically binds rust-bridge & captures via real JSON-RPC subprocess
    const autoRustService = createDiveService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'bus1'), PATH: fixture.binDir },
      homeDir: emptyHome,
      bridgeRepoRoot: emptyRepo,
      dataDir: path.join(fixture.workDir, 'state1'),
      spawnProcess: (_exe, _args, opts) => spawn(process.execPath, [fixture.scriptPath], opts),
    });
    try {
      const obsRes = await autoRustService.executeTool('dive_observe', {}, { settings: { driverBackend: 'auto' } });
      assert.equal(Boolean(obsRes.isError), false, JSON.stringify(obsRes));
      assert.equal(autoRustService.getLocalDriverBackend(), 'rust-bridge');
      assert.ok(Array.isArray(obsRes.output));
      const meta = JSON.parse(obsRes.output[0].text);
      assert.equal(meta.ok, true);
      assert.equal(meta.foregroundWindow.title, 'Bridge Window');

      const targetsRes = JSON.parse((await autoRustService.executeTool('dive_targets', { action: 'list' }, {})).output);
      assert.equal(targetsRes.driverBackend, 'rust-bridge');
      assert.equal(targetsRes.rustBridgeAvailable, true);
    } finally {
      await autoRustService.dispose();
    }

    // 2) driverBackend="auto" without cua-kiki-bridge installed (fresh bundled Kiki) -> smoothly falls back to legacy driver
    const fallbackService = createDiveService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'bus2'), PATH: '' },
      homeDir: emptyHome,
      bridgeRepoRoot: emptyRepo,
      dataDir: path.join(fixture.workDir, 'state2'),
      legacyDriverFactory: () => createTestDriver(),
    });
    try {
      const listRes = JSON.parse((await fallbackService.executeTool('dive_targets', { action: 'list' }, { settings: { driverBackend: 'auto' } })).output);
      assert.equal(listRes.ok, true);
      assert.equal(listRes.driverBackend, 'legacy');
      assert.equal(listRes.rustBridgeAvailable, false);
    } finally {
      await fallbackService.dispose();
    }

    // 3) Explicit driverBackend="rust-bridge" without binary -> honest bridge_binary_not_found error (no silent fallback)
    const strictRustService = createDiveService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'bus3'), PATH: '' },
      homeDir: emptyHome,
      bridgeRepoRoot: emptyRepo,
      dataDir: path.join(fixture.workDir, 'state3'),
      legacyDriverFactory: () => createTestDriver(),
    });
    try {
      const obsErr = await strictRustService.executeTool('dive_observe', {}, { settings: { driverBackend: 'rust-bridge' } });
      assert.equal(obsErr.isError, true);
      const parsed = JSON.parse(obsErr.output);
      assert.equal(parsed.ok, false);
      assert.equal(parsed.code, 'bridge_binary_not_found');
      assert.match(parsed.message, /cua-kiki-bridge/);
    } finally {
      await strictRustService.dispose();
    }

    // Direct createRustBridge missing binary error check
    const missingBridge = createRustBridge({
      binaryPath: '',
      env: { PATH: '' },
      homeDir: emptyHome,
      repoRoot: emptyRepo,
    });
    await assert.rejects(() => missingBridge.warmup(), (err) => err?.code === 'bridge_binary_not_found');
    await missingBridge.dispose();
  } finally {
    await rm(fixture.workDir, { recursive: true, force: true });
  }
});

test('cross-plugin kiki.cua.provider.v1 bus shares uu:*, pve:*, and v42:* remote targets seamlessly from kiki-dive', async () => {
  const workDir = await makeIsolatedTmpDir('provider-bus');
  const fakeKikiHome = path.join(workDir, 'kiki-home');
  const diveDataDir = path.join(fakeKikiHome, 'plugins', 'data', 'kiki-dive');
  const sharedBusDir = path.join(fakeKikiHome, 'plugins', 'data', 'kiki-cua', 'providers');

  // Even when kiki-dive passes its own dataDir or managed pluginRoot, busDir points to shared kiki-cua/providers
  assert.equal(
    resolveCuaProviderBusDir({ env: {}, dataDir: diveDataDir }),
    sharedBusDir,
  );
  assert.equal(
    resolveCuaProviderBusDir({ env: {}, context: { kikiHome: fakeKikiHome } }),
    sharedBusDir,
  );
  assert.equal(
    resolveCuaProviderBusDir({
      env: {},
      pluginRoot: path.join(fakeKikiHome, 'plugins', 'managed', 'kiki-dive'),
    }),
    sharedBusDir,
  );

  const remotePng = createSyntheticSurfacePng(800, 600, { x: 400, y: 300, radius: 14 });
  let uuTakeover = false;
  const receivedActs = [];

  const uuProvider = await createCuaProviderServer({
    providerId: 'kiki-uu-remote',
    displayName: 'UU Remote',
    busDir: sharedBusDir,
    handlers: {
      async listTargets() {
        return [
          {
            id: 'uu:1516862',
            kind: 'remote-desktop',
            label: 'Workshop PC',
            platform: 'windows',
            online: true,
            takeoverActive: uuTakeover,
            controlledBy: uuTakeover ? 'human' : 'agent',
            dimensions: { width: 1600, height: 900, scaleFactor: 1 },
            capabilities: ['screenshot', 'zoom', 'click', 'type', 'key', 'takeover'],
          },
          {
            id: 'pve:campus:103',
            kind: 'remote-vm',
            label: 'PVE VM 103',
            platform: 'windows',
            online: true,
            takeoverActive: false,
            controlledBy: 'agent',
            dimensions: { width: 1024, height: 768, scaleFactor: 1 },
            capabilities: ['screenshot', 'click', 'type', 'key', 'takeover'],
          },
        ];
      },
      async observe({ targetId }) {
        return {
          ok: true,
          targetId,
          mimeType: 'image/png',
          imageBase64: remotePng.toString('base64'),
          imageSize: { width: 800, height: 600 },
          logicalSize: { width: 1600, height: 900 },
          takeoverActive: uuTakeover,
        };
      },
      async act(body) {
        if (uuTakeover && !body.overrideHumanTakeover) {
          return { ok: false, code: 'human_takeover_active', takeoverActive: true, message: 'Locked by human' };
        }
        receivedActs.push(body);
        return { ok: true, executed: body.actions.length, results: body.actions.map((a) => ({ kind: a.kind, ok: true })) };
      },
      async takeover({ active }) {
        uuTakeover = Boolean(active);
        return { ok: true, takeoverActive: uuTakeover, controlledBy: uuTakeover ? 'human' : 'agent' };
      },
    },
  });

  const v42Provider = await createCuaProviderServer({
    providerId: 'kiki-v42',
    displayName: 'Vibe42 Fleet',
    busDir: sharedBusDir,
    handlers: {
      async listTargets() {
        return [
          {
            id: 'v42:i-demo:desktop',
            kind: 'remote-desktop',
            label: 'V42 Workstation',
            platform: 'linux',
            online: true,
            takeoverActive: false,
            controlledBy: 'agent',
            dimensions: { width: 1920, height: 1080, scaleFactor: 1 },
            capabilities: ['screenshot', 'click', 'type', 'key', 'takeover'],
          },
        ];
      },
    },
  });

  const driver = createTestDriver();
  assert.equal(driver.acquireRemoteLease, undefined);
  assert.equal(driver.releaseRemoteLease, undefined);

  const service = createDiveService({
    localDriver: driver,
    env: { KIKI_HOME: fakeKikiHome },
    dataDir: diveDataDir,
  });

  try {
    // L0 list returns instantaneously without probing providers; explicit refresh discovers live providers
    const coldList = JSON.parse((await service.executeTool('dive_targets', { action: 'list' }, {})).output);
    assert.equal(coldList.ok, true);
    assert.equal(coldList.freshness, 'cold');

    const listed = JSON.parse((await service.executeTool('dive_targets', { action: 'refresh' }, {})).output);
    assert.equal(listed.ok, true);
    assert.equal(listed.freshness, 'fresh');
    const ids = listed.targets.map((t) => t.id);
    assert.ok(ids.includes('local:primary'));
    assert.ok(ids.includes('uu:1516862'));
    assert.ok(ids.includes('pve:campus:103'));
    assert.ok(ids.includes('v42:i-demo:desktop'));

    const obs = await service.executeTool('dive_observe', { targetId: 'uu:1516862', overlay: 'grid' }, {});
    assert.equal(Boolean(obs.isError), false);
    const obsMeta = JSON.parse(obs.output[0].text);
    assert.equal(obsMeta.targetId, 'uu:1516862');
    assert.equal(obsMeta.providerId, 'kiki-uu-remote');
    const imgUrl = obs.output[1].imageUrl.url;
    assert.ok(isValidPngBuffer(Buffer.from(imgUrl.replace(/^data:image\/png;base64,/, ''), 'base64')));

    const actRes = await service.executeTool('dive_act', {
      targetId: 'uu:1516862',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(Boolean(actRes.isError), false, actRes.output);
    assert.equal(receivedActs.length, 1);

    const panelActRes = await service.handlePanelRequest(
      'action',
      { targetId: 'uu:1516862', kind: 'click', x: 250, y: 250 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(panelActRes.ok, true, JSON.stringify(panelActRes));
    assert.equal(receivedActs.length, 2);
    assert.equal(receivedActs[1].overrideHumanTakeover, true);

    // Engage remote takeover -> 409 blocks dive_act
    uuTakeover = true;
    const blocked = await service.executeTool('dive_act', {
      targetId: 'uu:1516862',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(blocked.isError, true);
    assert.equal(JSON.parse(blocked.output).code, 'human_takeover_active');
  } finally {
    await service.dispose();
    await uuProvider.close();
    await v42Provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('dive_run delegates to kikidive/rust-cua CLI, attaches final observation, and fails honestly on missing binary or non-complete runs', async () => {
  const workDir = await makeIsolatedTmpDir('dive-run');
  const emptyHome = path.join(workDir, 'empty-home');
  const emptyRepo = path.join(workDir, 'empty-repo');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });

  const cliBinName = process.platform === 'win32' ? 'kikidive.exe' : 'kikidive';
  const fakeCliPath = path.join(binDir, cliBinName);
  await writeFile(fakeCliPath, '', 'utf8');

  const mockCliScript = path.join(workDir, 'mock-dive-cli.mjs');
  await writeFile(
    mockCliScript,
    `const mode = process.env.MOCK_DIVE_CLI_MODE || 'ok';
const argv = process.argv.slice(2);
if (mode === 'ok') {
  process.stdout.write(JSON.stringify({
    task_id: '00000000-0000-4000-8000-000000000001',
    session_id: '00000000-0000-4000-8000-000000000002',
    route: 'skydive/default',
    provider: 'skydive',
    model: 'vision-v1',
    local_only: false,
    completed: true,
    hit_round_limit: false,
    summary: 'Opened settings and verified toggle.',
    actions_planned: 3,
    actions_executed: 3,
    cost_micro_usd: 120,
    echoed_argv: argv,
  }) + '\\n');
  process.exit(0);
} else if (mode === 'incomplete') {
  process.stdout.write(JSON.stringify({ completed: false, hit_round_limit: false, summary: 'Target dialog never appeared.' }) + '\\n');
  process.exit(0);
} else if (mode === 'round_limit') {
  process.stdout.write(JSON.stringify({ completed: false, hit_round_limit: true, summary: 'Reached max rounds.' }) + '\\n');
  process.exit(4);
} else if (mode === 'corrupt_zero') {
  process.stdout.write('not valid json');
  process.exit(0);
} else if (mode === 'fail_exit') {
  process.stderr.write('Missing ~/.kikidive/deskdive.toml credentials');
  process.exit(2);
}
`,
    'utf8',
  );

  try {
    // Unit checks on arg builder & probe
    assert.deepEqual(
      buildDiveCliArgs({ prompt: 'Open Notepad', configPath: '/tmp/deskdive.toml', headless: true }),
      ['--json', '--config', '/tmp/deskdive.toml', 'run', '--prompt', 'Open Notepad', '--headless'],
    );
    assert.deepEqual(
      parseDiveCliJsonOutput('noise line\n{"completed":true,"summary":"ok"}\n'),
      { completed: true, summary: 'ok' },
    );
    assert.equal(
      probeDiveCliBinary({ binaryPath: '', env: { PATH: binDir }, homeDir: emptyHome, repoRoot: emptyRepo }).path,
      fakeCliPath,
    );

    // 1) Missing CLI binary -> honest cli_binary_not_found error (zero fake success)
    const missingService = createDiveService({
      localDriver: createTestDriver(),
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-miss'), PATH: '' },
      homeDir: emptyHome,
      cliRepoRoot: emptyRepo,
      dataDir: path.join(workDir, 'state-miss'),
    });
    try {
      const missingRes = await missingService.executeTool('dive_run', { prompt: 'Open calculator' }, {});
      assert.equal(missingRes.isError, true);
      const parsed = JSON.parse(missingRes.output);
      assert.equal(parsed.ok, false);
      assert.equal(parsed.code, 'cli_binary_not_found');
      assert.match(parsed.message, /kikidive \/ rust-cua/);
    } finally {
      await missingService.dispose();
    }

    // 2) Successful run with real spawned mock CLI + attached post-run observation
    let cliMode = 'ok';
    const spawnedCalls = [];
    const runService = createDiveService({
      localDriver: createTestDriver(),
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-ok'), PATH: binDir },
      homeDir: emptyHome,
      cliRepoRoot: emptyRepo,
      dataDir: path.join(workDir, 'state-ok'),
      cliSpawnProcess: (exe, args, opts) => {
        spawnedCalls.push({ exe, args });
        return spawn(process.execPath, [mockCliScript, ...args], {
          ...opts,
          env: { ...process.env, MOCK_DIVE_CLI_MODE: cliMode },
        });
      },
    });
    try {
      const okRes = await runService.executeTool('dive_run', {
        prompt: 'Verify settings toggle',
        configPath: '/etc/kikidive.toml',
        headless: true,
        observeAfter: true,
      }, {});
      assert.equal(Boolean(okRes.isError), false, JSON.stringify(okRes));
      assert.equal(spawnedCalls[0].exe, fakeCliPath);
      assert.deepEqual(spawnedCalls[0].args, [
        '--json', '--config', '/etc/kikidive.toml', 'run', '--prompt', 'Verify settings toggle', '--headless',
      ]);
      assert.ok(Array.isArray(okRes.output));
      const payload = JSON.parse(okRes.output[0].text);
      assert.equal(payload.runResult.ok, true);
      assert.equal(payload.runResult.completed, true);
      assert.equal(payload.runResult.result.actions_executed, 3);
      assert.match(okRes.output[1].imageUrl.url, /^data:image\/png;base64,/);

      // 3) Failure modes never turn into ok:true
      for (const [mode, expectedCode] of [
        ['incomplete', 'task_incomplete'],
        ['round_limit', 'round_limit_reached'],
        ['corrupt_zero', 'invalid_cli_output'],
        ['fail_exit', 'dive_run_failed'],
      ]) {
        cliMode = mode;
        const failRes = await runService.executeTool('dive_run', { prompt: 'Test failure', observeAfter: false }, {});
        assert.equal(failRes.isError, true, `mode=${mode} must return isError:true`);
        const parsed = JSON.parse(failRes.output);
        assert.equal(parsed.ok, false);
        assert.equal(parsed.code, expectedCode);
      }

      // 4) Manual Human Takeover blocks dive_run before spawning CLI
      cliMode = 'ok';
      const beforeTakeoverCount = spawnedCalls.length;
      await runService.executeTool('dive_targets', { action: 'takeover', targetId: 'local:primary', takeoverActive: true }, {});
      const beforeBlockedRunCount = spawnedCalls.length;
      const blockedRun = await runService.executeTool('dive_run', { prompt: 'Should be blocked' }, {});
      assert.equal(blockedRun.isError, true);
      assert.equal(JSON.parse(blockedRun.output).code, 'human_takeover_active');
      assert.equal(spawnedCalls.length, beforeBlockedRunCount);
      assert.equal(spawnedCalls.slice(beforeTakeoverCount).some((c) => c.args.includes('run')), false);
    } finally {
      await runService.dispose();
    }

    // Direct runDiveCli empty prompt guard
    const emptyPrompt = await runDiveCli({ prompt: '   ' });
    assert.equal(emptyPrompt.ok, false);
    assert.equal(emptyPrompt.code, 'invalid_prompt');
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('autoYield defaults to false (normal mouse moves do not interrupt dive_act) while explicit autoYield and manual Takeover stay enforced', async () => {
  const workDir = await makeIsolatedTmpDir('auto-yield');
  const driver = createTestDriver();
  const service = createDiveService({
    localDriver: driver,
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  try {
    // Default settings: autoYield=false, takeoverThresholdPx=0
    const first = await service.executeTool('dive_act', {
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, { settings: {} });
    assert.equal(Boolean(first.isError), false, first.output);

    for (const delta of [1, 48, 250]) {
      driver.setPhysicalCursor(driver.state.cursor.x + delta, driver.state.cursor.y);
      const res = await service.executeTool('dive_act', {
        actions: [{ kind: 'click', x: 300, y: 300 }, { kind: 'type', text: 'hello' }],
        observeAfter: false,
      }, { settings: {} });
      assert.equal(Boolean(res.isError), false, `delta=${delta} must not interrupt when autoYield=false`);
      const parsed = JSON.parse(res.output);
      assert.equal(parsed.ok, true);
      assert.equal(parsed.executed, 2);
      assert.equal(parsed.takeoverActive, false);
    }
    assert.equal(driver.state.stopCalls, 0);

    // Explicit autoYield=true trips beyond threshold
    driver.setPhysicalCursor(driver.state.cursor.x + 120, driver.state.cursor.y);
    const tripped = await service.executeTool('dive_act', {
      actions: [{ kind: 'click', x: 400, y: 400 }],
      observeAfter: false,
    }, { settings: { autoYield: true, takeoverThresholdPx: 60 } });
    assert.equal(tripped.isError, true);
    const trippedJson = JSON.parse(tripped.output);
    assert.equal(trippedJson.code, 'human_takeover_active');
    assert.equal(trippedJson.thresholdPx, 60);

    // Agent cannot self-release human takeover; trusted panel can
    const forgedUnlock = await service.executeTool('dive_targets', {
      action: 'takeover',
      targetId: 'local:primary',
      takeoverActive: false,
      fromHumanPanel: true,
    }, {});
    assert.equal(forgedUnlock.isError, true);
    assert.equal(JSON.parse(forgedUnlock.output).code, 'human_takeover_active');

    const panelUnlock = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(panelUnlock.ok, true);
    assert.equal(panelUnlock.takeoverActive, false);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('E5/E8/E12 extension slots use distinct dive-* IDs and cover all 6 dive_* tools without colliding with kiki-cua', async () => {
  const workDir = await makeIsolatedTmpDir('slots');
  const service = createDiveService({
    localDriver: createTestDriver(),
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus') },
    dataDir: path.join(workDir, 'state'),
  });
  const diveSlots = createDiveSlotHandlers(service);
  try {
    const desc = await diveSlots['E12:server-gui-slots']({ kind: 'describe' }, {});
    const ids = desc.guiSlots.map((s) => s.id);
    assert.ok(ids.includes('dive-preview-toolbar'));
    assert.ok(ids.includes('dive-preview-slash'));
    assert.ok(ids.includes('dive-tool-card'));
    assert.ok(ids.includes('dive-target-capsule'));
    assert.ok(ids.every((id) => !id.startsWith('cua-')), 'Slot IDs must not collide with kiki-cua');

    const slashSlot = desc.guiSlots.find((s) => s.slot === 'slash-command');
    assert.equal(slashSlot.command, 'dive-preview');

    const toolCard = desc.guiSlots.find((s) => s.slot === 'tool-card-renderer');
    assert.deepEqual(toolCard.toolNames, ['dive_targets', 'dive_observe', 'dive_act', 'dive_windows', 'dive_run', 'dive_control']);
    assert.ok(desc.guiSlots.every((s) => typeof s.icon === 'string' && s.icon.length > 0), 'Every E12 GUI slot must explicitly declare icon');
    assert.equal(diveSlots['E8:tool-pipeline'], undefined, 'Dead E8 passthrough handler must be removed');
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

const hostRunnerPath = process.env.KIKI_HOST_RUNNER
  ? path.resolve(process.env.KIKI_HOST_RUNNER)
  : path.join(kikiPluginsRoot, '.tmp', 'hostRunner.mjs');

test('Kiki hostRunner JSON-RPC lifecycle (handshake, register, activate, panel-request, shutdown)', {
  skip: !existsSync(hostRunnerPath),
}, async () => {
  const workDir = await makeIsolatedTmpDir('host-runner');
  const child = spawn(process.execPath, [hostRunnerPath, path.join(pluginRoot, 'entry.mjs')], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: {
      ...process.env,
      KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'),
      KIKI_HOME: path.join(workDir, 'kiki-home'),
    },
  });

  const rl = createInterface({ input: child.stdout });
  const events = [];
  const pending = new Map();
  let readyResolve;
  const readyPromise = new Promise((resolve) => { readyResolve = resolve; });

  rl.on('line', (line) => {
    if (!line.trim()) return;
    let msg;
    try { msg = JSON.parse(line); } catch { return; }
    events.push(msg);
    if (msg.method === 'ready') readyResolve(msg);
    if (msg.id !== undefined && pending.has(msg.id)) {
      const waiter = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) waiter.reject(new Error(msg.error.message || JSON.stringify(msg.error)));
      else waiter.resolve(msg.result);
    }
  });

  const rpcCall = (id, method, params) => new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    child.stdin.write(`${JSON.stringify({ id, method, params })}\n`);
  });

  try {
    const hs = await rpcCall(1, 'handshake', { version: 1 });
    assert.deepEqual(hs, { version: 1 });
    await readyPromise;

    const registeredNames = events
      .filter((e) => e.method === 'register')
      .map((e) => e.params.tool.name);
    assert.deepEqual(registeredNames, ['dive_targets', 'dive_observe', 'dive_act', 'dive_windows', 'dive_run', 'dive_control']);

    const actRes = await rpcCall(2, 'activate', {
      settings: { driverBackend: 'legacy', defaultMaxWidth: 1280, autoYield: false },
      dataDir: path.join(workDir, 'data'),
    });
    assert.equal(actRes.ok, true);

    const panelState = await rpcCall(3, 'panel-request', {
      action: 'state',
      args: {},
      settings: { driverBackend: 'legacy', defaultMaxWidth: 1280 },
    });
    assert.equal(panelState.ok, true);
    assert.ok(Array.isArray(panelState.targets));

    const shut = await rpcCall(4, 'shutdown', {});
    assert.equal(shut, true);
  } finally {
    rl.close();
    try { child.kill(); } catch {}
    await rm(workDir, { recursive: true, force: true });
  }
});

test('P2-01: real entry.mjs without fake driver lease injection delivers remote dive_act and panel action to isolated loopback provider', async () => {
  const workDir = await makeIsolatedTmpDir('p2-01-entry-remote');
  const fakeKikiHome = path.join(workDir, 'kiki-home');
  const sharedBusDir = path.join(fakeKikiHome, 'plugins', 'data', 'kiki-cua', 'providers');
  const diveDataDir = path.join(fakeKikiHome, 'plugins', 'data', 'kiki-dive');
  await mkdir(sharedBusDir, { recursive: true });

  const received = [];
  let remoteTakeover = false;
  const provider = await createCuaProviderServer({
    providerId: 'kiki-uu-remote',
    displayName: 'Isolated Loopback Provider',
    busDir: sharedBusDir,
    handlers: {
      async listTargets() {
        return [
          {
            id: 'uu:loopback-1',
            kind: 'remote-desktop',
            label: 'Loopback Remote Desktop',
            platform: 'win32',
            online: true,
            takeoverActive: remoteTakeover,
            controlledBy: remoteTakeover ? 'human' : 'agent',
            dimensions: { width: 1280, height: 720, scaleFactor: 1 },
            capabilities: ['screenshot', 'click', 'move', 'type', 'key', 'takeover'],
          },
        ];
      },
      async act(body) {
        if (remoteTakeover && !body.overrideHumanTakeover) {
          return { ok: false, code: 'human_takeover_active', takeoverActive: true, message: 'Locked by human' };
        }
        received.push(body);
        return { ok: true, executed: body.actions.length, results: body.actions.map((a) => ({ kind: a.kind, ok: true })) };
      },
      async takeover({ active }) {
        remoteTakeover = Boolean(active);
        return { ok: true, takeoverActive: remoteTakeover, controlledBy: remoteTakeover ? 'human' : 'agent' };
      },
    },
  });

  const entryMod = await import(`../entry.mjs?p201=${Date.now()}`);
  const registeredTools = new Map();
  entryMod.register({
    registerTool(def, handler) {
      registeredTools.set(def.name, handler);
    },
  });

  const ctx = {
    kikiHome: fakeKikiHome,
    dataDir: diveDataDir,
    settings: { driverBackend: 'legacy' },
  };
  await entryMod.activate(ctx);
  try {
    const diveAct = registeredTools.get('dive_act');
    assert.equal(typeof diveAct, 'function');

    const toolRes = await diveAct({
      targetId: 'uu:loopback-1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, ctx);
    assert.equal(Boolean(toolRes.isError), false, toolRes.output);
    assert.equal(received.length, 1);
    assert.equal(received[0].targetId, 'uu:loopback-1');
    assert.equal(received[0].actions[0].kind, 'click');

    const panelRes = await entryMod.handlePanelRequest('action', {
      targetId: 'uu:loopback-1',
      kind: 'click',
      x: 320,
      y: 240,
    }, ctx);
    assert.equal(panelRes.ok, true, JSON.stringify(panelRes));
    assert.equal(received.length, 2);
    assert.equal(received[1].overrideHumanTakeover, true);
  } finally {
    await entryMod.deactivate();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('P2-02: Human Takeover immediately aborts in-flight dive_run, IPC stop-only cleanup hands back cleanly, and failed embedded cleanup still locks', async () => {
  const workDir = await makeIsolatedTmpDir('p2-02-takeover');
  const emptyHome = path.join(workDir, 'empty-home');
  const emptyRepo = path.join(workDir, 'empty-repo');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });

  const cliBinName = process.platform === 'win32' ? 'kikidive.exe' : 'kikidive';
  const fakeCliPath = path.join(binDir, cliBinName);
  await writeFile(fakeCliPath, '', 'utf8');

  const markerFile = path.join(workDir, 'post-abort-marker.txt');
  const longRunScript = path.join(workDir, 'long-dive-cli.mjs');
  await writeFile(
    longRunScript,
    `import { writeFileSync } from 'node:fs';
const mode = process.env.LONG_CLI_MODE || 'slow';
if (mode === 'fast') {
  process.stdout.write(JSON.stringify({ completed: true, summary: 'fast ok', actions_executed: 1 }) + '\\n');
  process.exit(0);
}
setTimeout(() => {
  writeFileSync(${JSON.stringify(markerFile)}, 'ran-to-end');
  process.stdout.write(JSON.stringify({ completed: true, summary: 'should have aborted' }) + '\\n');
  process.exit(0);
}, 10_000);
`,
    'utf8',
  );

  // Part A + B: IPC-mode Rust bridge where stop() is authoritative and releaseAll() returns Unsupported (-32004)
  let ipcCoreState = 'running';
  let ipcStopCalls = 0;
  let ipcReleaseAllCalls = 0;
  let ipcResumeCalls = 0;
  let ipcClickCalls = 0;
  let ipcGeneration = 1;
  let ipcEpoch = 1;

  const ipcDriver = {
    platform: process.platform,
    backend: 'rust-bridge',
    isReady: () => true,
    getBackendMode: () => 'ipc',
    getReadyInfo: () => ({
      backend: 'cua-kiki-bridge',
      mode: 'ipc',
      capabilities: ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'executeBatch'],
    }),
    warmup: async () => ({ ok: true }),
    status: async () => ({
      ok: true,
      mode: 'ipc',
      capabilities: ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'executeBatch'],
      session: { state: ipcCoreState, generation_id: ipcGeneration, execution_epoch: ipcEpoch },
    }),
    setCoexistence: async () => ({ ok: true }),
    listMonitors: async () => ({
      virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
      cursor: { x: 100, y: 100 },
      monitors: [{ id: 'local:monitor-0', index: 0, deviceName: 'Primary', primary: true, bounds: { x: 0, y: 0, width: 1920, height: 1080 }, dpiX: 96, scaleFactor: 1 }],
    }),
    getCursorPos: async () => ({ x: 100, y: 100 }),
    capture: async () => ({
      imageBase64: createSyntheticSurfacePng(32, 18, { x: 16, y: 9, radius: 4 }).toString('base64'),
      imageSize: { width: 32, height: 18 },
      logicalSize: { width: 1920, height: 1080 },
      targetOrigin: { x: 0, y: 0 },
      cursor: { x: 100, y: 100 },
      observationId: 42,
      sameFrameZoomAvailable: false,
    }),
    mouseClick: async () => {
      ipcClickCalls += 1;
      return { ok: true, blocked: false, outcome: { status: 'executed', observation_id: 42 } };
    },
    executeBatch: async (steps) => {
      ipcClickCalls += steps.length;
      return {
        ok: true,
        items: steps.map((_, idx) => ({ index: idx, outcome: 'executed' })),
        cleanup: { attempted: false, confirmed: true },
      };
    },
    stop: async () => {
      ipcStopCalls += 1;
      ipcCoreState = 'paused';
      ipcEpoch += 1;
      return { ok: true, session: { state: ipcCoreState, generation_id: ipcGeneration, execution_epoch: ipcEpoch } };
    },
    resume: async () => {
      ipcResumeCalls += 1;
      ipcCoreState = 'running';
      ipcEpoch += 1;
      return { ok: true, session: { state: ipcCoreState, generation_id: ipcGeneration, execution_epoch: ipcEpoch } };
    },
    releaseAllInputs: async () => {
      ipcReleaseAllCalls += 1;
      const err = new Error('unsupported: releaseAll without terminating the session is not exposed by CoreIpcRequest v2');
      err.code = 'unsupported';
      err.rpcCode = -32004;
      throw err;
    },
    dispose: async () => {},
  };

  let cliMode = 'slow';
  let childSpawnedResolve;
  const childSpawned = new Promise((resolve) => { childSpawnedResolve = resolve; });

  const service = createDiveService({
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: emptyHome,
    bridgeRepoRoot: emptyRepo,
    cliRepoRoot: emptyRepo,
    dataDir: path.join(workDir, 'state'),
    rustBridgeFactory: () => ipcDriver,
    cliSpawnProcess: (_exe, args, opts) => {
      const child = spawn(process.execPath, [longRunScript, ...args], {
        ...opts,
        env: { ...process.env, LONG_CLI_MODE: cliMode },
      });
      childSpawnedResolve?.();
      childSpawnedResolve = null;
      return child;
    },
  });

  // Create a stub bridge file so auto selects rustBridgeFactory
  const fakeBridge = path.join(binDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBridge, '', 'utf8');

  try {
    await service.activate({ dataDir: path.join(workDir, 'state'), settings: { driverBackend: 'auto' } });

    // Launch slow in-flight dive_run
    const inFlightRun = service.executeTool('dive_run', {
      prompt: 'Long running task',
      observeAfter: true,
    }, { settings: { driverBackend: 'auto' } });

    await childSpawned;
    await new Promise((r) => setTimeout(r, 80));

    // Engage Human Takeover from panel while dive_run is in flight
    const takeoverRes = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: true, reason: 'human_grabbed_control' },
      { settings: { driverBackend: 'auto' } },
      { fromHumanPanel: true },
    );
    assert.equal(takeoverRes.ok, true, JSON.stringify(takeoverRes));
    assert.equal(takeoverRes.takeoverActive, true);
    assert.equal(ipcStopCalls, 1, 'IPC stop() must be called on takeover');
    assert.equal(ipcReleaseAllCalls, 0, 'IPC mode must not call unsupported releaseAllInputs()');

    // In-flight dive_run must abort immediately with human_takeover_active
    const runResult = await inFlightRun;
    assert.equal(runResult.isError, true);
    const runJson = JSON.parse(runResult.output);
    assert.equal(runJson.ok, false);
    assert.equal(runJson.code, 'human_takeover_active');
    assert.equal(runJson.interruptedByTakeover, true);
    assert.equal(existsSync(markerFile), false, 'Aborted dive_run must not complete or run further steps');

    // Hand back control from panel -> must succeed (not locked by unsupported releaseAll!)
    const handbackRes = await service.handlePanelRequest(
      'takeover',
      { targetId: 'local:primary', active: false },
      { settings: { driverBackend: 'auto' } },
      { fromHumanPanel: true },
    );
    assert.equal(handbackRes.ok, true, JSON.stringify(handbackRes));
    assert.equal(handbackRes.takeoverActive, false);
    assert.equal(ipcResumeCalls, 1);

    // New dive_run and dive_act work cleanly after handback
    cliMode = 'fast';
    const nextRun = await service.executeTool('dive_run', {
      prompt: 'Quick follow-up',
      observeAfter: false,
    }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(nextRun.isError), false, nextRun.output);
    assert.equal(JSON.parse(nextRun.output).ok, true);

    const nextAct = await service.executeTool('dive_act', {
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(nextAct.isError), false, nextAct.output);
    assert.equal(JSON.parse(nextAct.output).executed, 1);
    assert.equal(ipcClickCalls, 1);
    assert.equal(existsSync(markerFile), false, 'Old aborted task must never resume after handback');

    // Part C: Embedded mode returning Unsupported on releaseAllInputs must NEVER be treated as cleaned up
    const brokenEmbeddedDriver = {
      ...ipcDriver,
      getBackendMode: () => 'embedded',
      getReadyInfo: () => ({ backend: 'cua-kiki-bridge', mode: 'embedded', capabilities: ['screenshot', 'click', 'takeover'] }),
      status: async () => ({ ok: true, mode: 'embedded', capabilities: ['screenshot', 'click', 'takeover'], session: { state: 'running', generation_id: 1, execution_epoch: 1 } }),
      stop: async () => ({ ok: true }),
      releaseAllInputs: async () => {
        const err = new Error('unsupported');
        err.code = 'unsupported';
        err.rpcCode = -32004;
        throw err;
      },
    };
    const embeddedSvc = createDiveService({
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-emb'), PATH: binDir },
      homeDir: emptyHome,
      bridgeRepoRoot: emptyRepo,
      dataDir: path.join(workDir, 'state-emb'),
      rustBridgeFactory: () => brokenEmbeddedDriver,
    });
    try {
      await embeddedSvc.activate({ dataDir: path.join(workDir, 'state-emb'), settings: { driverBackend: 'rust-bridge' } });
      const badTakeover = await embeddedSvc.handlePanelRequest(
        'takeover',
        { targetId: 'local:primary', active: true },
        { settings: { driverBackend: 'rust-bridge' } },
        { fromHumanPanel: true },
      );
      assert.equal(badTakeover.ok, false);
      assert.equal(badTakeover.code, 'takeover_cleanup_failed');
      const blockedHandback = await embeddedSvc.handlePanelRequest(
        'takeover',
        { targetId: 'local:primary', active: false },
        { settings: { driverBackend: 'rust-bridge' } },
        { fromHumanPanel: true },
      );
      assert.equal(blockedHandback.ok, false);
      assert.equal(blockedHandback.code, 'takeover_cleanup_unconfirmed');
    } finally {
      await embeddedSvc.dispose();
    }
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('P2-03: DryRun batch (planned) and serial (planned/accepted) outcomes report executed:0 and preserve per-item outcome vs Standard executed', async () => {
  const workDir = await makeIsolatedTmpDir('p2-03-dryrun');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeBridge = path.join(binDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBridge, '', 'utf8');

  let executionMode = 'dry_run';
  const bridgeDouble = {
    platform: process.platform,
    backend: 'rust-bridge',
    isReady: () => true,
    getBackendMode: () => 'ipc',
    getReadyInfo: () => ({
      backend: 'cua-kiki-bridge',
      mode: 'ipc',
      capabilities: ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'executeBatch'],
    }),
    warmup: async () => ({ ok: true }),
    status: async () => ({
      ok: true,
      mode: 'ipc',
      capabilities: ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'executeBatch'],
      session: { state: 'running', generation_id: 1, execution_epoch: 1 },
    }),
    setCoexistence: async () => ({ ok: true }),
    listMonitors: async () => ({
      virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
      cursor: { x: 50, y: 50 },
      monitors: [{ id: 'local:monitor-0', index: 0, deviceName: 'Primary', primary: true, bounds: { x: 0, y: 0, width: 1920, height: 1080 }, dpiX: 96, scaleFactor: 1 }],
    }),
    getCursorPos: async () => ({ x: 50, y: 50 }),
    capture: async () => ({
      imageBase64: createSyntheticSurfacePng(32, 18, { x: 16, y: 9, radius: 4 }).toString('base64'),
      imageSize: { width: 32, height: 18 },
      logicalSize: { width: 1920, height: 1080 },
      targetOrigin: { x: 0, y: 0 },
      cursor: { x: 50, y: 50 },
      observationId: 10,
      sameFrameZoomAvailable: false,
    }),
    executeBatch: async (steps) => ({
      ok: true,
      // Simulate cua-kiki-bridge protocol.rs:2514 which counts Planned in receipt.executed
      executed: steps.length,
      items: steps.map((_, index) => ({
        index,
        outcome: executionMode === 'dry_run' ? 'planned' : 'executed',
      })),
      cleanup: { attempted: false, confirmed: true },
    }),
    mouseClick: async () => ({
      ok: true,
      blocked: false,
      outcome: executionMode === 'dry_run'
        ? { status: 'accepted', observation_id: 10 }
        : { status: 'executed', observation_id: 10, queued_ms: 1, execution_ms: 2 },
    }),
    stop: async () => ({ ok: true }),
    dispose: async () => {},
  };

  const service = createDiveService({
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    bridgeRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'state'),
    rustBridgeFactory: () => bridgeDouble,
  });

  try {
    // 1) Observe first to populate observationId so executeBatch path is taken
    const obsRes = await service.executeTool('dive_observe', {}, { settings: { driverBackend: 'rust-bridge' } });
    assert.equal(Boolean(obsRes.isError), false, JSON.stringify(obsRes));

    // 2) DryRun batch: executed MUST be 0, planned MUST be 2, dryRun MUST be true
    executionMode = 'dry_run';
    const dryBatch = await service.executeTool('dive_act', {
      actions: [
        { kind: 'move', x: 200, y: 200 },
        { kind: 'click', x: 500, y: 500 },
      ],
      observeAfter: false,
    }, { settings: { driverBackend: 'rust-bridge' } });
    assert.equal(Boolean(dryBatch.isError), false, dryBatch.output);
    const dryBatchJson = JSON.parse(dryBatch.output);
    assert.equal(dryBatchJson.ok, true);
    assert.equal(dryBatchJson.executed, 0);
    assert.equal(dryBatchJson.planned, 2);
    assert.equal(dryBatchJson.dryRun, true);
    assert.deepEqual(dryBatchJson.results.map((r) => r.outcome), ['planned', 'planned']);

    // 3) DryRun serial path (autoYield/threshold disables batch aggregation)
    const drySerial = await service.executeTool('dive_act', {
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, { settings: { driverBackend: 'rust-bridge', autoYield: true, takeoverThresholdPx: 60 } });
    assert.equal(Boolean(drySerial.isError), false, drySerial.output);
    const drySerialJson = JSON.parse(drySerial.output);
    assert.equal(drySerialJson.ok, true);
    assert.equal(drySerialJson.executed, 0);
    assert.equal(drySerialJson.accepted, 1);
    assert.equal(drySerialJson.dryRun, true);
    assert.equal(drySerialJson.results[0].outcome, 'accepted');

    // 4) Standard mode batch: executed MUST equal 2, planned/dryRun omitted
    executionMode = 'standard';
    const stdBatch = await service.executeTool('dive_act', {
      actions: [
        { kind: 'move', x: 200, y: 200 },
        { kind: 'click', x: 500, y: 500 },
      ],
      observeAfter: false,
    }, { settings: { driverBackend: 'rust-bridge' } });
    assert.equal(Boolean(stdBatch.isError), false, stdBatch.output);
    const stdBatchJson = JSON.parse(stdBatch.output);
    assert.equal(stdBatchJson.ok, true);
    assert.equal(stdBatchJson.executed, 2);
    assert.equal(stdBatchJson.planned, undefined);
    assert.equal(stdBatchJson.dryRun, undefined);
    assert.deepEqual(stdBatchJson.results.map((r) => r.outcome), ['executed', 'executed']);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('P2-04: auto mode dynamically routes unsupported capabilities (SoM, windows, restore, clipboard, hold_key, window-target) to built-in driver while strict rust-bridge fails honestly', async () => {
  const workDir = await makeIsolatedTmpDir('p2-04-auto-routing');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeBridge = path.join(binDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  await writeFile(fakeBridge, '', 'utf8');

  const rustCalls = [];
  const legacyCalls = [];

  function makeRustDouble(mode) {
    const caps = mode === 'ipc'
      ? ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'executeBatch']
      : ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'windows_list', 'windows_focus', 'executeBatch'];
    return {
      platform: process.platform,
      backend: 'rust-bridge',
      isReady: () => true,
      getBackendMode: () => mode,
      getReadyInfo: () => ({ backend: 'cua-kiki-bridge', mode, capabilities: caps }),
      warmup: async () => ({ ok: true }),
      status: async () => ({
        ok: true,
        mode,
        capabilities: caps,
        session: { state: 'running', generation_id: 1, execution_epoch: 1 },
      }),
      setCoexistence: async () => ({ ok: true }),
      listMonitors: async () => ({
        virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
        cursor: { x: 100, y: 100 },
        monitors: [{ id: 'local:monitor-0', index: 0, deviceName: 'Primary', primary: true, bounds: { x: 0, y: 0, width: 1920, height: 1080 }, dpiX: 96, scaleFactor: 1 }],
      }),
      getCursorPos: async () => ({ x: 100, y: 100 }),
      capture: async (params) => {
        rustCalls.push({ method: 'capture', overlay: params.overlay, hwnd: params.hwnd });
        if (params.overlay === 'som') {
          const err = new Error('overlay "som" is unsupported by cua-kiki-bridge');
          err.code = 'unsupported';
          throw err;
        }
        return {
          imageBase64: createSyntheticSurfacePng(32, 18, { x: 16, y: 9, radius: 4 }).toString('base64'),
          imageSize: { width: 32, height: 18 },
          logicalSize: { width: 1920, height: 1080 },
          targetOrigin: { x: 0, y: 0 },
          cursor: { x: 100, y: 100 },
          observationId: 11,
          sameFrameZoomAvailable: false,
        };
      },
      listWindows: async () => {
        rustCalls.push({ method: 'listWindows' });
        if (mode === 'ipc') {
          const err = new Error('unsupported: window enumeration is not exposed by CoreIpcRequest v2');
          err.code = 'unsupported';
          throw err;
        }
        return { windows: [{ hwnd: '0x1234', windowId: '0x1234', title: 'Notepad' }] };
      },
      focusWindow: async (hwnd) => {
        rustCalls.push({ method: 'focusWindow', hwnd });
        if (mode === 'ipc') {
          const err = new Error('unsupported: focusWindow is not exposed by CoreIpcRequest v2');
          err.code = 'unsupported';
          throw err;
        }
        return { hwnd, windowId: hwnd, title: 'Notepad' };
      },
      restoreWindow: async () => {
        rustCalls.push({ method: 'restoreWindow' });
        const err = new Error('unsupported: restoreWindow requires WinIO');
        err.code = 'unsupported';
        throw err;
      },
      clipboardGet: async () => {
        rustCalls.push({ method: 'clipboardGet' });
        const err = new Error('unsupported: clipboard');
        err.code = 'unsupported';
        throw err;
      },
      clipboardSet: async () => {
        rustCalls.push({ method: 'clipboardSet' });
        const err = new Error('unsupported: clipboard');
        err.code = 'unsupported';
        throw err;
      },
      holdKey: async () => {
        rustCalls.push({ method: 'holdKey' });
        const err = new Error('unsupported: holdKey');
        err.code = 'unsupported';
        throw err;
      },
      mouseClick: async (p) => {
        rustCalls.push({ method: 'mouseClick', modifiers: p.modifiers });
        return { ok: true, blocked: false, outcome: { status: 'executed', observation_id: 11 } };
      },
      executeBatch: async (steps) => {
        rustCalls.push({ method: 'executeBatch', count: steps.length });
        return { ok: true, items: steps.map((_, idx) => ({ index: idx, outcome: 'executed' })), cleanup: { attempted: false, confirmed: true } };
      },
      stop: async () => ({ ok: true }),
      releaseAllInputs: async () => {
        if (mode === 'ipc') {
          const err = new Error('unsupported');
          err.code = 'unsupported';
          throw err;
        }
        return { ok: true };
      },
      dispose: async () => {},
    };
  }

  function makeLegacyDouble() {
    const base = createTestDriver();
    const wrap = (name, fn) => async (...args) => {
      legacyCalls.push({ method: name });
      return fn(...args);
    };
    return {
      ...base,
      capture: wrap('capture', base.capture),
      listWindows: wrap('listWindows', base.listWindows),
      focusWindow: wrap('focusWindow', base.focusWindow),
      restoreWindow: wrap('restoreWindow', base.restoreWindow),
      clipboardGet: wrap('clipboardGet', base.clipboardGet),
      clipboardSet: wrap('clipboardSet', base.clipboardSet),
      holdKey: wrap('holdKey', base.holdKey),
      mouseClick: wrap('mouseClick', base.mouseClick),
      releaseAllInputs: wrap('releaseAllInputs', base.releaseAllInputs),
    };
  }

  // Test IPC-mode Rust bridge under driverBackend='auto'
  const autoService = createDiveService({
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-auto'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    bridgeRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'state-auto'),
    rustBridgeFactory: () => makeRustDouble('ipc'),
    legacyDriverFactory: () => makeLegacyDouble(),
  });

  try {
    // Normal capture -> goes to Rust bridge
    const normalObs = await autoService.executeTool('dive_observe', {}, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(normalObs.isError), false, JSON.stringify(normalObs));
    assert.equal(rustCalls.filter((c) => c.method === 'capture').length, 1);

    // SoM capture -> dynamically routes to built-in driver BEFORE sending to Rust
    const somObs = await autoService.executeTool('dive_observe', { overlay: 'som' }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(somObs.isError), false, JSON.stringify(somObs));
    assert.equal(rustCalls.filter((c) => c.method === 'capture' && c.overlay === 'som').length, 0);
    assert.equal(legacyCalls.filter((c) => c.method === 'capture').length, 1);

    // Windows list (full bounds/dpi/elevated), focus + pinTarget, restore -> all route to built-in in IPC mode
    const winList = JSON.parse((await autoService.executeTool('dive_windows', { action: 'list' }, { settings: { driverBackend: 'auto' } })).output);
    assert.equal(winList.ok, true);
    assert.ok(winList.windows[0].bounds && winList.windows[0].dpi);
    assert.equal(rustCalls.filter((c) => c.method === 'listWindows').length, 0);

    const winFocus = JSON.parse((await autoService.executeTool('dive_windows', { action: 'focus', hwnd: '0x1042A', pinTarget: true }, { settings: { driverBackend: 'auto' } })).output);
    assert.equal(winFocus.ok, true);
    assert.equal(winFocus.pinnedTargetId, 'local:window:0x1042A');

    const winRestore = JSON.parse((await autoService.executeTool('dive_windows', { action: 'restore', hwnd: '0x1042A' }, { settings: { driverBackend: 'auto' } })).output);
    assert.equal(winRestore.ok, true);
    assert.equal(rustCalls.filter((c) => c.method === 'restoreWindow').length, 0);

    // Window-scoped observe & act work in auto mode
    const winObs = await autoService.executeTool('dive_observe', { targetId: 'local:window:0x1042A' }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(winObs.isError), false, JSON.stringify(winObs));
    const winAct = await autoService.executeTool('dive_act', {
      targetId: 'local:window:0x1042A',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(winAct.isError), false, winAct.output);

    // Clipboard, hold_key, modifier click route to built-in; plain click routes to Rust
    const mixedAct = await autoService.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: [
        { kind: 'clipboard_set', text: 'dive-auto-clip' },
        { kind: 'clipboard_get' },
        { kind: 'hold_key', key: 'Space', durationMs: 60 },
        { kind: 'click', x: 400, y: 400, modifiers: ['Control'] },
        { kind: 'click', x: 500, y: 500 },
      ],
      observeAfter: false,
    }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(mixedAct.isError), false, mixedAct.output);
    const mixedJson = JSON.parse(mixedAct.output);
    assert.equal(mixedJson.executed, 5);
    assert.equal(mixedJson.results[1].text, 'dive-auto-clip');
    assert.equal(rustCalls.filter((c) => ['clipboardSet', 'clipboardGet', 'holdKey'].includes(c.method)).length, 0);
    // Because the most recent local:primary capture was SoM (built-in driver without Rust observationId),
    // plain click safely uses Rust mouseClick instead of sending a null sourceObservationId to executeBatch.
    assert.equal(rustCalls.filter((c) => c.method === 'mouseClick').length, 1);

    // After a fresh Rust capture (which supplies observationId), plain click aggregates into Rust executeBatch
    const freshRustObs = await autoService.executeTool('dive_observe', { targetId: 'local:primary' }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(freshRustObs.isError), false, JSON.stringify(freshRustObs));
    const batchedAct = await autoService.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(batchedAct.isError), false, batchedAct.output);
    assert.equal(rustCalls.filter((c) => c.method === 'executeBatch').length, 1);

    // Same takeover guard blocks fallback-routed actions too!
    await autoService.handlePanelRequest('takeover', { targetId: 'local:primary', active: true }, { settings: { driverBackend: 'auto' } }, { fromHumanPanel: true });
    const blockedRestore = await autoService.executeTool('dive_windows', { action: 'restore', hwnd: '0x1042A' }, { settings: { driverBackend: 'auto' } });
    assert.equal(blockedRestore.isError, true);
    assert.equal(JSON.parse(blockedRestore.output).code, 'human_takeover_active');
    const blockedClip = await autoService.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'clipboard_set', text: 'blocked' }],
      observeAfter: false,
    }, { settings: { driverBackend: 'auto' } });
    assert.equal(blockedClip.isError, true);
    assert.equal(JSON.parse(blockedClip.output).code, 'human_takeover_active');
    assert.ok(legacyCalls.some((c) => c.method === 'releaseAllInputs'), 'Takeover must also release fallback driver inputs');
  } finally {
    await autoService.dispose();
  }

  // Strict driverBackend='rust-bridge' must honestly report capability gaps without falling back
  const strictService = createDiveService({
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-strict'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    bridgeRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'state-strict'),
    rustBridgeFactory: () => makeRustDouble('ipc'),
    legacyDriverFactory: () => {
      throw new Error('strict rust-bridge must never instantiate fallback driver');
    },
  });
  try {
    const strictSom = await strictService.executeTool('dive_observe', { overlay: 'som' }, { settings: { driverBackend: 'rust-bridge' } });
    assert.equal(strictSom.isError, true);
    assert.equal(JSON.parse(strictSom.output).code, 'unsupported_capability');

    const strictClip = await strictService.executeTool('dive_act', {
      actions: [{ kind: 'clipboard_get' }],
      observeAfter: false,
    }, { settings: { driverBackend: 'rust-bridge' } });
    assert.equal(strictClip.isError, true);
    assert.equal(JSON.parse(strictClip.output).code, 'unsupported');
  } finally {
    await strictService.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('P2-05: dive-cli preserves structured CLI error codes (config, human_takeover_active) on non-zero and zero exits', async () => {
  const workDir = await makeIsolatedTmpDir('p2-05-cli-errors');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeCliPath = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, '', 'utf8');

  const scriptPath = path.join(workDir, 'err-cli.mjs');
  await writeFile(
    scriptPath,
    `const mode = process.env.ERR_MODE;
if (mode === 'config_exit3') {
  process.stdout.write(JSON.stringify({ ok: false, error: 'config', detail: 'Invalid model configuration: Cannot read configuration (entity not found)' }) + '\\n');
  process.exit(3);
}
if (mode === 'takeover_exit1') {
  process.stdout.write(JSON.stringify({ ok: false, error: 'human_takeover_active', detail: 'Local desktop is locked by human takeover' }) + '\\n');
  process.exit(1);
}
if (mode === 'ok_false_exit0') {
  process.stdout.write(JSON.stringify({ ok: false, error: 'provider_unavailable', detail: 'No provider configured' }) + '\\n');
  process.exit(0);
}
`,
    'utf8',
  );

  try {
    for (const [mode, expectedCode, expectedExit] of [
      ['config_exit3', 'config', 3],
      ['takeover_exit1', 'human_takeover_active', 1],
      ['ok_false_exit0', 'provider_unavailable', 0],
    ]) {
      const res = await runDiveCli({
        prompt: 'test',
        binaryPath: fakeCliPath,
        spawnProcess: (_exe, args, opts) => spawn(process.execPath, [scriptPath, ...args], {
          ...opts,
          env: { ...process.env, ERR_MODE: mode },
        }),
      });
      assert.equal(res.ok, false);
      assert.equal(res.code, expectedCode, `mode=${mode} must project exact error code`);
      assert.equal(res.exitCode, expectedExit);
      assert.equal(res.result.error, expectedCode);
      assert.ok(res.message.length > 0);
    }
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

const realBridgeBinPath = (process.env.KIKI_DIVE_REAL_BRIDGE_BIN || '').trim();
const realCliBinPath = (process.env.KIKI_DIVE_REAL_CLI_BIN || '').trim();

test('Real binary E2E: cua-kiki-bridge (no-resident embedded vs isolated DryRun IPC resident) and rust-cua CLI error projection', {
  skip: !(realBridgeBinPath && realCliBinPath && existsSync(realBridgeBinPath) && existsSync(realCliBinPath)),
}, async () => {
  const workDir = await makeIsolatedTmpDir('real-bin-e2e');
  let daemon = null;
  try {
    // 1. P2-05: real CLI binary through entry.mjs dive_run projects code="config"
    const entryMod = await import(`../entry.mjs?realbin=${Date.now()}`);
    const registered = new Map();
    entryMod.register({ registerTool(def, h) { registered.set(def.name, h); } });
    const entryCtx = {
      kikiHome: path.join(workDir, 'kiki-home-entry'),
      dataDir: path.join(workDir, 'data-entry'),
      settings: { driverBackend: 'legacy', cliBinaryPath: realCliBinPath },
    };
    await entryMod.activate(entryCtx);
    try {
      const cliErrRes = await registered.get('dive_run')({
        prompt: 'test',
        configPath: path.join(workDir, 'missing.toml'),
        headless: true,
        observeAfter: false,
      }, entryCtx);
      assert.equal(cliErrRes.isError, true);
      const cliErrJson = JSON.parse(cliErrRes.output);
      assert.equal(cliErrJson.code, 'config');
      assert.equal(cliErrJson.exitCode, 3);
      assert.equal(cliErrJson.result?.error, 'config');
    } finally {
      await entryMod.deactivate();
    }

    // 2. No-resident (Embedded) real cua-kiki-bridge: auto preserves SoM & full window metadata; strict fails honestly
    const unusedEndpoint = process.platform === 'win32'
      ? `\\\\.\\pipe\\kiki-dive-test-emb-${process.pid}-${Date.now()}`
      : path.join(workDir, 'unused.sock');
    const embProbe = createRustBridge({ binaryPath: realBridgeBinPath, ipcEndpoint: unusedEndpoint, embedded: true });
    const embStatus = await embProbe.status();
    assert.equal(embStatus.mode, 'embedded');
    await embProbe.dispose();

    const embSvc = createDiveService({
      bridgeIpcEndpoint: unusedEndpoint,
      bridgeEmbedded: true,
      env: { ...process.env, KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-emb') },
      dataDir: path.join(workDir, 'data-emb'),
    });
    try {
      const embSettings = { driverBackend: 'auto', bridgeBinaryPath: realBridgeBinPath, defaultMaxWidth: 640 };
      const embObs = await embSvc.executeTool('dive_observe', { maxWidth: 640 }, { settings: embSettings });
      assert.equal(Boolean(embObs.isError), false);
      const embPng = Buffer.from(embObs.output[1].imageUrl.url.replace(/^data:image\/png;base64,/, ''), 'base64');
      assert.ok(isValidPngBuffer(embPng));

      const embSom = await embSvc.executeTool('dive_observe', { overlay: 'som', maxWidth: 640 }, { settings: embSettings });
      assert.equal(Boolean(embSom.isError), false);
      const embWins = JSON.parse((await embSvc.executeTool('dive_windows', { action: 'list' }, { settings: embSettings })).output);
      assert.equal(embWins.ok, true);
      assert.ok(embWins.count > 0 && embWins.windows[0].bounds);
    } finally {
      await embSvc.dispose();
    }

    const strictEmbSvc = createDiveService({
      bridgeIpcEndpoint: unusedEndpoint,
      bridgeEmbedded: true,
      env: { ...process.env, KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-strict-emb') },
      dataDir: path.join(workDir, 'data-strict-emb'),
    });
    try {
      const strictSom = await strictEmbSvc.executeTool('dive_observe', { overlay: 'som' }, {
        settings: { driverBackend: 'rust-bridge', bridgeBinaryPath: realBridgeBinPath },
      });
      assert.equal(strictSom.isError, true);
      assert.equal(JSON.parse(strictSom.output).code, 'unsupported_capability');
    } finally {
      await strictEmbSvc.dispose();
    }

    // 3. Isolated DryRun resident (IPC mode): auto routing + DryRun executed:0 + IPC takeover/handback without killing daemon
    const dryEndpoint = process.platform === 'win32'
      ? `\\\\.\\pipe\\kiki-dive-test-ipc-${process.pid}-${Date.now()}`
      : path.join(workDir, 'dryrun.sock');
    const dryConfig = path.join(workDir, 'dryrun.toml');
    await writeFile(dryConfig, '[control]\nexecution_mode = "dry_run"\n', 'utf8');

    let daemonStderr = '';
    daemon = spawn(realCliBinPath, ['--config', dryConfig, '--ipc-endpoint', dryEndpoint, 'daemon', 'run', '--headless'], {
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true,
    });
    daemon.stderr.on('data', (chunk) => { daemonStderr += chunk.toString('utf8'); });

    let ipcConnected = false;
    for (let i = 0; i < 40; i += 1) {
      if (daemon.exitCode !== null) {
        throw new Error(`Isolated DryRun daemon exited early (${daemon.exitCode}): ${daemonStderr}`);
      }
      const probe = createRustBridge({ binaryPath: realBridgeBinPath, ipcEndpoint: dryEndpoint });
      let st = null;
      try {
        st = await probe.status({ timeoutMs: 2500 });
      } catch {
        st = null;
      } finally {
        try { await probe.dispose(); } catch {}
      }
      if (st && st.mode === 'ipc') {
        assert.ok(!st.capabilities.includes('windows_list'));
        ipcConnected = true;
        break;
      }
      await new Promise((r) => setTimeout(r, 250));
    }
    assert.equal(ipcConnected, true, `Failed to connect to isolated DryRun IPC resident: ${daemonStderr}`);

    const ipcSvc = createDiveService({
      bridgeIpcEndpoint: dryEndpoint,
      env: { ...process.env, KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-ipc') },
      dataDir: path.join(workDir, 'data-ipc'),
    });
    try {
      const ipcSettings = { driverBackend: 'auto', bridgeBinaryPath: realBridgeBinPath, defaultMaxWidth: 640 };

      const ipcWins = JSON.parse((await ipcSvc.executeTool('dive_windows', { action: 'list' }, { settings: ipcSettings })).output);
      assert.equal(ipcWins.ok, true);
      assert.ok(ipcWins.count > 0 && ipcWins.windows[0].bounds);

      const ipcSom = await ipcSvc.executeTool('dive_observe', { overlay: 'som', maxWidth: 640 }, { settings: ipcSettings });
      assert.equal(Boolean(ipcSom.isError), false);

      const ipcObs = await ipcSvc.executeTool('dive_observe', { maxWidth: 640 }, { settings: ipcSettings });
      assert.equal(Boolean(ipcObs.isError), false);

      const dryAct = await ipcSvc.executeTool('dive_act', {
        actions: [{ kind: 'move', x: 500, y: 500 }],
        observeAfter: false,
      }, { settings: ipcSettings });
      assert.equal(Boolean(dryAct.isError), false, dryAct.output);
      const dryActJson = JSON.parse(dryAct.output);
      assert.equal(dryActJson.ok, true);
      assert.equal(dryActJson.executed, 0);
      assert.equal(dryActJson.dryRun, true);

      const tkOn = await ipcSvc.handlePanelRequest('takeover', { targetId: 'local:primary', active: true, reason: 'ipc_e2e' }, { settings: ipcSettings }, { fromHumanPanel: true });
      assert.equal(tkOn.ok, true, JSON.stringify(tkOn));
      assert.equal(tkOn.takeoverActive, true);

      const blockedAct = await ipcSvc.executeTool('dive_act', { actions: [{ kind: 'move', x: 500, y: 500 }], observeAfter: false }, { settings: ipcSettings });
      assert.equal(blockedAct.isError, true);
      assert.equal(JSON.parse(blockedAct.output).code, 'human_takeover_active');

      const tkOff = await ipcSvc.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, { settings: ipcSettings }, { fromHumanPanel: true });
      assert.equal(tkOff.ok, true, JSON.stringify(tkOff));
      assert.equal(tkOff.takeoverActive, false);

      const postAct = await ipcSvc.executeTool('dive_act', { actions: [{ kind: 'move', x: 500, y: 500 }], observeAfter: false }, { settings: ipcSettings });
      assert.equal(Boolean(postAct.isError), false, postAct.output);
      assert.equal(JSON.parse(postAct.output).executed, 0);
      assert.equal(daemon.exitCode, null);
    } finally {
      await ipcSvc.dispose();
    }

    const strictIpcSvc = createDiveService({
      bridgeIpcEndpoint: dryEndpoint,
      env: { ...process.env, KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-strict-ipc') },
      dataDir: path.join(workDir, 'data-strict-ipc'),
    });
    try {
      await assert.rejects(
        () => strictIpcSvc.executeTool('dive_windows', { action: 'list' }, {
          settings: { driverBackend: 'rust-bridge', bridgeBinaryPath: realBridgeBinPath },
        }),
        /unsupported/i,
      );
    } finally {
      await strictIpcSvc.dispose();
    }

    // 4. R2-1: Same service instance, same real IPC bridge toggles rust-bridge <-> auto bidirectionally without restarting bridge
    const toggleSvc = createDiveService({
      bridgeIpcEndpoint: dryEndpoint,
      env: { ...process.env, KIKI_CUA_BUS_DIR: path.join(workDir, 'bus-toggle') },
      dataDir: path.join(workDir, 'data-toggle'),
    });
    try {
      const strictSettings = { driverBackend: 'rust-bridge', bridgeBinaryPath: realBridgeBinPath };
      const autoSettings = { driverBackend: 'auto', bridgeBinaryPath: realBridgeBinPath };

      // strict -> auto
      await assert.rejects(
        () => toggleSvc.executeTool('dive_windows', { action: 'list' }, { settings: strictSettings }),
        /unsupported/i,
      );
      const afterSwitchToAuto = JSON.parse((await toggleSvc.executeTool('dive_windows', { action: 'list' }, { settings: autoSettings })).output);
      assert.equal(afterSwitchToAuto.ok, true);
      assert.ok(afterSwitchToAuto.count > 0 && afterSwitchToAuto.windows[0].bounds);

      // auto -> strict
      await assert.rejects(
        () => toggleSvc.executeTool('dive_windows', { action: 'list' }, { settings: strictSettings }),
        /unsupported/i,
      );

      // strict -> auto again
      const secondAuto = JSON.parse((await toggleSvc.executeTool('dive_windows', { action: 'list' }, { settings: autoSettings })).output);
      assert.equal(secondAuto.ok, true);
      assert.ok(secondAuto.count > 0 && secondAuto.windows[0].bounds);
      assert.equal(daemon.exitCode, null);
    } finally {
      await toggleSvc.dispose();
    }

    // 5. R2-2: Through real entry.mjs against isolated DryRun IPC resident, auto fallback writes
    // (hold_key with invalid & valid keys, clipboard_set, serial mouse_down/up) MUST NOT enter C# Win32 writes or mutate clipboard.
    const prevEnvEndpoint = process.env.RUSTCUA_IPC_ENDPOINT;
    process.env.RUSTCUA_IPC_ENDPOINT = dryEndpoint;
    const entryModR2 = await import(`../entry.mjs?realbin-r2=${Date.now()}`);
    const r2Tools = new Map();
    entryModR2.register({ registerTool(def, h) { r2Tools.set(def.name, h); } });
    const r2Ctx = {
      kikiHome: path.join(workDir, 'kiki-home-r2'),
      dataDir: path.join(workDir, 'data-r2'),
      settings: {
        driverBackend: 'auto',
        bridgeBinaryPath: realBridgeBinPath,
        cliBinaryPath: realCliBinPath,
      },
    };
    await entryModR2.activate(r2Ctx);
    try {
      const diveAct = r2Tools.get('dive_act');
      const diveWindows = r2Tools.get('dive_windows');
      // Capture current real clipboard baseline via read-only clipboard_get
      const clipBeforeRes = await diveAct({ actions: [{ kind: 'clipboard_get' }], observeAfter: false }, r2Ctx);
      assert.equal(Boolean(clipBeforeRes.isError), false, clipBeforeRes.output);
      const clipBeforeText = JSON.parse(clipBeforeRes.output).results[0].text;

      const sentinelClip = `__KIKI_DIVE_DRYRUN_SENTINEL_${Date.now()}__`;
      const dryFallbackRes = await diveAct({
        actions: [
          { kind: 'hold_key', key: 'NON_KEY_R2_CONTROL', durationMs: 60 },
          { kind: 'hold_key', key: 'Space', durationMs: 60 },
          { kind: 'clipboard_set', text: sentinelClip },
          { kind: 'mouse_down', x: 500, y: 500, button: 'left' },
          { kind: 'mouse_up', x: 500, y: 500, button: 'left' },
        ],
        observeAfter: false,
      }, r2Ctx);
      assert.equal(Boolean(dryFallbackRes.isError), false, `DryRun fallback write must plan instead of entering C# writer: ${dryFallbackRes.output}`);
      const dryFallbackJson = JSON.parse(dryFallbackRes.output);
      assert.equal(dryFallbackJson.ok, true);
      assert.equal(dryFallbackJson.executed, 0);
      assert.equal(dryFallbackJson.planned, 5);
      assert.equal(dryFallbackJson.dryRun, true);
      assert.deepEqual(
        dryFallbackJson.results.map((r) => [r.kind, r.outcome]),
        [
          ['hold_key', 'planned'],
          ['hold_key', 'planned'],
          ['clipboard_set', 'planned'],
          ['mouse_down', 'planned'],
          ['mouse_up', 'planned'],
        ],
      );

      // Verify real clipboard was NOT mutated
      const clipAfterRes = await diveAct({ actions: [{ kind: 'clipboard_get' }], observeAfter: false }, r2Ctx);
      assert.equal(Boolean(clipAfterRes.isError), false, clipAfterRes.output);
      assert.equal(JSON.parse(clipAfterRes.output).results[0].text, clipBeforeText);

      // Also verify entry.mjs bidirectional mode toggle on same loaded instance
      const r2StrictCtx = { ...r2Ctx, settings: { ...r2Ctx.settings, driverBackend: 'rust-bridge' } };
      const strictWinRes = await diveWindows({ action: 'list' }, r2StrictCtx);
      assert.equal(strictWinRes.isError, true);
      assert.equal(JSON.parse(strictWinRes.output).code, 'unsupported');
      const autoWinRes = await diveWindows({ action: 'list' }, r2Ctx);
      assert.equal(Boolean(autoWinRes.isError), false, autoWinRes.output);
      assert.ok(JSON.parse(autoWinRes.output).count > 0);
    } finally {
      await entryModR2.deactivate();
      if (prevEnvEndpoint === undefined) delete process.env.RUSTCUA_IPC_ENDPOINT;
      else process.env.RUSTCUA_IPC_ENDPOINT = prevEnvEndpoint;
    }
  } finally {
    if (daemon && daemon.exitCode === null) {
      try { daemon.kill(); } catch {}
      await new Promise((r) => setTimeout(r, 200));
    }
    await rm(workDir, { recursive: true, force: true });
  }
});

test('R2 seams (unit): same-bridge driverBackend toggle updates policy without respawn, serial mouse_down/up routes by actual path, and IPC DryRun vs Standard gates fallback writes', async () => {
  const workDir = await makeIsolatedTmpDir('r2-seams-unit');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeBridge = path.join(binDir, process.platform === 'win32' ? 'cua-kiki-bridge.exe' : 'cua-kiki-bridge');
  const fakeCli = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeBridge, '', 'utf8');
  await writeFile(fakeCli, '', 'utf8');

  const statusScript = path.join(workDir, 'daemon-status-cli.mjs');
  await writeFile(
    statusScript,
    `const mode = process.env.MOCK_RESIDENT_MODE || 'dry_run';
process.stdout.write(JSON.stringify({
  settings: { mode },
  instance: { pid: 12345 },
}) + '\\n');
process.exit(0);
`,
    'utf8',
  );

  let bridgeInstantiations = 0;
  let fallbackWriteCount = 0;
  let residentMode = 'dry_run';

  const makeBridge = () => {
    bridgeInstantiations += 1;
    const caps = ['screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'takeover', 'executeBatch'];
    return {
      platform: process.platform,
      backend: 'rust-bridge',
      isReady: () => true,
      getBackendMode: () => 'ipc',
      getBackendInstance: () => ({ pid: 12345, service_instance_id: `inst-${residentMode}` }),
      getReadyInfo: () => ({ backend: 'cua-kiki-bridge', mode: 'ipc', capabilities: caps, instance: { pid: 12345, service_instance_id: `inst-${residentMode}` } }),
      warmup: async () => ({ ok: true }),
      status: async () => ({ ok: true, mode: 'ipc', capabilities: caps, session: { state: 'running', generation_id: 1, execution_epoch: 1 }, instance: { pid: 12345, service_instance_id: `inst-${residentMode}` } }),
      setCoexistence: async () => ({ ok: true }),
      listMonitors: async () => ({
        virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
        cursor: { x: 50, y: 50 },
        monitors: [{ id: 'local:monitor-0', index: 0, deviceName: 'Primary', primary: true, bounds: { x: 0, y: 0, width: 1920, height: 1080 }, dpiX: 96, scaleFactor: 1 }],
      }),
      getCursorPos: async () => ({ x: 50, y: 50 }),
      listWindows: async () => {
        const err = new Error('unsupported: window enumeration is not exposed by CoreIpcRequest v2');
        err.code = 'unsupported';
        throw err;
      },
      mouseDown: async () => {
        const err = new Error('unsupported: mouseDown cannot be expressed by CoreAction v2');
        err.code = 'unsupported';
        throw err;
      },
      mouseUp: async () => {
        const err = new Error('unsupported: mouseUp cannot be expressed by CoreAction v2');
        err.code = 'unsupported';
        throw err;
      },
      stop: async () => ({ ok: true }),
      dispose: async () => {},
    };
  };

  const makeFallback = () => {
    const base = createTestDriver();
    return {
      ...base,
      holdKey: async (...args) => { fallbackWriteCount += 1; return base.holdKey(...args); },
      clipboardSet: async (...args) => { fallbackWriteCount += 1; return base.clipboardSet(...args); },
      mouseDown: async (...args) => { fallbackWriteCount += 1; return base.mouseDown(...args); },
      mouseUp: async (...args) => { fallbackWriteCount += 1; return base.mouseUp(...args); },
      restoreWindow: async (...args) => { fallbackWriteCount += 1; return base.restoreWindow(...args); },
    };
  };

  const svc = createDiveService({
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    bridgeRepoRoot: path.join(workDir, 'repo'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'state'),
    rustBridgeFactory: makeBridge,
    legacyDriverFactory: makeFallback,
    cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [statusScript, ...args], {
      ...opts,
      env: { ...process.env, MOCK_RESIDENT_MODE: residentMode },
    }),
  });

  try {
    const strictCfg = { driverBackend: 'rust-bridge', bridgeBinaryPath: fakeBridge, cliBinaryPath: fakeCli };
    const autoCfg = { driverBackend: 'auto', bridgeBinaryPath: fakeBridge, cliBinaryPath: fakeCli };

    // 1) strict -> auto -> strict -> auto without respawning bridge
    await assert.rejects(() => svc.executeTool('dive_windows', { action: 'list' }, { settings: strictCfg }), /unsupported/i);
    const autoList = JSON.parse((await svc.executeTool('dive_windows', { action: 'list' }, { settings: autoCfg })).output);
    assert.equal(autoList.ok, true);
    await assert.rejects(() => svc.executeTool('dive_windows', { action: 'list' }, { settings: strictCfg }), /unsupported/i);
    assert.equal(bridgeInstantiations, 1, 'Toggling driverBackend on same bridge must reuse live instance');

    // 2) DryRun IPC: serial mouse_down/up (no observationId -> cannot batch!), hold_key, clipboard_set, restoreWindow do NOT call fallback driver
    residentMode = 'dry_run';
    const dryRes = await svc.executeTool('dive_act', {
      actions: [
        { kind: 'hold_key', key: 'Space', durationMs: 50 },
        { kind: 'clipboard_set', text: 'nope' },
        { kind: 'mouse_down', x: 500, y: 500 },
        { kind: 'mouse_up', x: 500, y: 500 },
      ],
      observeAfter: false,
    }, { settings: autoCfg });
    assert.equal(Boolean(dryRes.isError), false, dryRes.output);
    const dryJson = JSON.parse(dryRes.output);
    assert.equal(dryJson.executed, 0);
    assert.equal(dryJson.planned, 4);
    assert.equal(dryJson.dryRun, true);
    const dryRestore = JSON.parse((await svc.executeTool('dive_windows', { action: 'restore', hwnd: '0x1042A' }, { settings: autoCfg })).output);
    assert.equal(dryRestore.dryRun, true);
    assert.equal(dryRestore.executed, 0);
    assert.equal(dryRestore.planned, 1);
    assert.equal(fallbackWriteCount, 0, 'DryRun IPC must never invoke real fallback writers');

    // 3) Standard IPC: fallback writes execute normally!
    residentMode = 'standard';
    const stdRes = await svc.executeTool('dive_act', {
      actions: [
        { kind: 'hold_key', key: 'Space', durationMs: 50 },
        { kind: 'clipboard_set', text: 'yes' },
        { kind: 'mouse_down', x: 500, y: 500 },
        { kind: 'mouse_up', x: 500, y: 500 },
      ],
      observeAfter: false,
    }, { settings: autoCfg });
    assert.equal(Boolean(stdRes.isError), false, stdRes.output);
    const stdJson = JSON.parse(stdRes.output);
    assert.equal(stdJson.executed, 4);
    assert.equal(stdJson.dryRun, undefined);
    assert.equal(fallbackWriteCount, 4, 'Standard IPC must still run built-in fallback writes normally');

    // 4) Strict rust-bridge serial mouse_down fails honestly without falling back
    const strictDown = await svc.executeTool('dive_act', {
      actions: [{ kind: 'mouse_down', x: 500, y: 500 }],
      observeAfter: false,
    }, { settings: strictCfg });
    assert.equal(strictDown.isError, true);
    assert.equal(JSON.parse(strictDown.output).code, 'unsupported');
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});
