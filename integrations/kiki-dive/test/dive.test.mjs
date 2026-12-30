import { panelContext, inputClient, screenFixture } from './panel-client.mjs';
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
import { createCuaProviderServer } from './loopback-provider.mjs';
import { resolveCuaProviderBusDir } from '../lib/provider-bus.mjs';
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

async function createMockBridgeFixture({ binaryName = 'divekit-bridge' } = {}) {
  const workDir = await makeIsolatedTmpDir('rust-bridge');
  const scriptPath = path.join(workDir, 'mock-bridge.mjs');
  const logPath = path.join(workDir, 'bridge-log.jsonl');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeBinaryPath = path.join(
    binDir,
    process.platform === 'win32' ? `${binaryName}.exe` : binaryName,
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
  assert.equal(manifest.version, '0.2.0');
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
    { schemaVersion: 1, id: 'preview', label: 'Dive Preview', slot: 'workspace', path: './panel.html' },
  ]);
  assert.equal(xk.prerequisites?.schemaVersion, 1);
  assert.equal(xk.prerequisites?.items?.[0]?.id, 'kikidive');
  assert.equal(xk.prerequisites?.items?.[0]?.setting, 'managedCliBinaryPath');
  for (const bin of ['divekit-bridge', 'cua-kiki-bridge', 'kikidive', 'rust-cua', 'adb', 'ssh', 'uuyc-cli', 'v42', 'powershell.exe', 'pwsh', 'osascript', 'xdotool', 'ydotool', 'grim']) {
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

test('Rust bridge binary probing priority (setting > env > PATH > home > repo), divekit-bridge PATH auto/strict handshake, legacy cua-kiki-bridge compat, graceful fallback, and strict error', async () => {
  const fixture = await createMockBridgeFixture({ binaryName: 'divekit-bridge' });
  const legacyFixture = await createMockBridgeFixture({ binaryName: 'cua-kiki-bridge' });
  try {
    const newBinName = process.platform === 'win32' ? 'divekit-bridge.exe' : 'divekit-bridge';
    const envDivekitBin = path.join(fixture.workDir, 'env-divekit-bridge');
    const envKikiBin = path.join(fixture.workDir, 'env-kiki-bridge');
    const envLegacyBin = path.join(fixture.workDir, 'env-legacy-bridge');
    await writeFile(envDivekitBin, '', 'utf8');
    await writeFile(envKikiBin, '', 'utf8');
    await writeFile(envLegacyBin, '', 'utf8');

    const fakeHome = path.join(fixture.workDir, 'home');
    const homeBin = path.join(fakeHome, '.kikidive', 'bin', newBinName);
    await mkdir(path.dirname(homeBin), { recursive: true });
    await writeFile(homeBin, '', 'utf8');

    const emptyHome = path.join(fixture.workDir, 'empty-home');
    const emptyRepo = path.join(fixture.workDir, 'empty-repo');
    const pathSep = process.platform === 'win32' ? ';' : ':';

    // Priority: explicit > DIVEKIT_BRIDGE_BIN > KIKI_DIVE_BRIDGE_BIN > RUSTCUA_KIKI_BRIDGE_BIN > PATH > ~/.kikidive/bin
    assert.equal(
      probeRustBridgeBinary({
        binaryPath: fixture.fakeBinaryPath,
        env: { DIVEKIT_BRIDGE_BIN: envDivekitBin, KIKI_DIVE_BRIDGE_BIN: envKikiBin, PATH: fixture.binDir },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }).source,
      'setting',
    );
    assert.equal(
      resolveRustBridgeBinaryPath({
        binaryPath: '',
        env: {
          DIVEKIT_BRIDGE_BIN: envDivekitBin,
          KIKI_DIVE_BRIDGE_BIN: envKikiBin,
          RUSTCUA_KIKI_BRIDGE_BIN: envLegacyBin,
          PATH: fixture.binDir,
        },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }),
      envDivekitBin,
    );
    assert.equal(
      resolveRustBridgeBinaryPath({
        binaryPath: '',
        env: {
          KIKI_DIVE_BRIDGE_BIN: envKikiBin,
          RUSTCUA_KIKI_BRIDGE_BIN: envLegacyBin,
          PATH: fixture.binDir,
        },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }),
      envKikiBin,
    );
    assert.equal(
      resolveRustBridgeBinaryPath({
        binaryPath: '',
        env: { RUSTCUA_KIKI_BRIDGE_BIN: envLegacyBin, PATH: fixture.binDir },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }),
      envLegacyBin,
    );
    // divekit-bridge on PATH wins over legacy cua-kiki-bridge even when legacy dir appears earlier in PATH
    const bothPathProbe = probeRustBridgeBinary({
      binaryPath: '',
      env: { PATH: `${legacyFixture.binDir}${pathSep}${fixture.binDir}` },
      homeDir: emptyHome,
      repoRoot: emptyRepo,
    });
    assert.equal(bothPathProbe.source, 'path');
    assert.equal(bothPathProbe.path, fixture.fakeBinaryPath);
    // Legacy cua-kiki-bridge alone on PATH remains discoverable for backward compatibility
    const legacyPathProbe = probeRustBridgeBinary({
      binaryPath: '',
      env: { PATH: legacyFixture.binDir },
      homeDir: emptyHome,
      repoRoot: emptyRepo,
    });
    assert.equal(legacyPathProbe.source, 'path');
    assert.equal(legacyPathProbe.path, legacyFixture.fakeBinaryPath);
    assert.equal(
      probeRustBridgeBinary({
        binaryPath: '',
        env: { PATH: '' },
        homeDir: fakeHome,
        repoRoot: emptyRepo,
      }).path,
      homeBin,
    );

    // 1a) driverBackend="auto" with ONLY divekit-bridge on PATH -> discovers divekit-bridge & completes real JSON-RPC handshake
    let autoSpawnedExe = '';
    const autoRustService = createDiveService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'bus1'), PATH: fixture.binDir },
      homeDir: emptyHome,
      bridgeRepoRoot: emptyRepo,
      dataDir: path.join(fixture.workDir, 'state1'),
      spawnProcess: (exe, _args, opts) => {
        autoSpawnedExe = exe;
        return spawn(process.execPath, [fixture.scriptPath], opts);
      },
    });
    try {
      const obsRes = await autoRustService.executeTool('dive_observe', {}, { settings: { driverBackend: 'auto' } });
      assert.equal(Boolean(obsRes.isError), false, JSON.stringify(obsRes));
      assert.equal(autoSpawnedExe, fixture.fakeBinaryPath);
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

    // 1b) driverBackend="rust-bridge" (strict) with ONLY divekit-bridge on PATH -> succeeds without bridge_binary_not_found
    let strictSpawnedExe = '';
    const strictFoundService = createDiveService({
      env: { KIKI_CUA_BUS_DIR: path.join(fixture.workDir, 'bus1b'), PATH: fixture.binDir },
      homeDir: emptyHome,
      bridgeRepoRoot: emptyRepo,
      dataDir: path.join(fixture.workDir, 'state1b'),
      spawnProcess: (exe, _args, opts) => {
        strictSpawnedExe = exe;
        return spawn(process.execPath, [fixture.scriptPath], opts);
      },
    });
    try {
      const obsRes = await strictFoundService.executeTool('dive_observe', {}, { settings: { driverBackend: 'rust-bridge' } });
      assert.equal(Boolean(obsRes.isError), false, JSON.stringify(obsRes));
      assert.equal(strictSpawnedExe, fixture.fakeBinaryPath);
      assert.equal(strictFoundService.getLocalDriverBackend(), 'rust-bridge');
      const targetsRes = JSON.parse((await strictFoundService.executeTool('dive_targets', { action: 'list' }, {})).output);
      assert.equal(targetsRes.driverBackend, 'rust-bridge');
      assert.equal(targetsRes.rustBridgeAvailable, true);
    } finally {
      await strictFoundService.dispose();
    }

    // 1c) Backward compatibility: ONLY legacy cua-kiki-bridge on PATH still binds rust-bridge in auto mode
    let legacySpawnedExe = '';
    const legacyCompatService = createDiveService({
      env: { KIKI_CUA_BUS_DIR: path.join(legacyFixture.workDir, 'bus1c'), PATH: legacyFixture.binDir },
      homeDir: emptyHome,
      bridgeRepoRoot: emptyRepo,
      dataDir: path.join(legacyFixture.workDir, 'state1c'),
      spawnProcess: (exe, _args, opts) => {
        legacySpawnedExe = exe;
        return spawn(process.execPath, [legacyFixture.scriptPath], opts);
      },
    });
    try {
      const obsRes = await legacyCompatService.executeTool('dive_observe', {}, { settings: { driverBackend: 'auto' } });
      assert.equal(Boolean(obsRes.isError), false, JSON.stringify(obsRes));
      assert.equal(legacySpawnedExe, legacyFixture.fakeBinaryPath);
      assert.equal(legacyCompatService.getLocalDriverBackend(), 'rust-bridge');
    } finally {
      await legacyCompatService.dispose();
    }

    // 2) driverBackend="auto" without divekit-bridge or cua-kiki-bridge installed -> smoothly falls back to legacy driver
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
      assert.match(parsed.message, /divekit-bridge/);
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
    await rm(legacyFixture.workDir, { recursive: true, force: true });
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
    assert.equal(JSON.parse(actRes.output).code, 'device_runtime_unavailable');

    const panelActRes = await service.handlePanelRequest(
      'action',
      { targetId: 'uu:1516862', kind: 'click', x: 250, y: 250 },
      {},
      { fromHumanPanel: true },
    );
    assert.equal(panelActRes.code, 'input_stream_required');
    assert.deepEqual(receivedActs, []);
  } finally {
    await service.dispose();
    await uuProvider.close();
    await v42Provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('dive_run delegates to kikidive CLI, attaches final observation, and fails honestly on missing binary or non-complete runs', async () => {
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
      assert.match(parsed.message, /kikidive/);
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

      // An unavailable runtime cannot create a local lock that blocks the CLI later.
      cliMode = 'ok';
      const pause = await runService.executeTool('dive_targets', { action: 'takeover', targetId: 'local:primary', takeoverActive: true }, {});
      assert.equal(JSON.parse(pause.output).code, 'device_runtime_unavailable');
      const next = await runService.executeTool('dive_run', { prompt: 'No ghost lock', observeAfter: false }, {});
      assert.equal(JSON.parse(next.output).ok, true);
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

test('P2-01 (D4 Anti-Slop): real entry.mjs refuses legacy kiki.cua.provider.v1 write fallback when DeviceRuntime is offline, and routes writes exclusively through DeviceRuntime when online', async () => {
  const workDir = await makeIsolatedTmpDir('p2-01-entry-remote');
  const fakeKikiHome = path.join(workDir, 'kiki-home');
  const sharedBusDir = path.join(fakeKikiHome, 'plugins', 'data', 'kiki-cua', 'providers');
  const diveDataDir = path.join(fakeKikiHome, 'plugins', 'data', 'kiki-dive');
  await mkdir(sharedBusDir, { recursive: true });

  const legacyReceived = [];
  let directoryReads = 0;
  const provider = await createCuaProviderServer({
    providerId: 'kiki-uu-remote',
    displayName: 'Isolated Loopback Provider',
    busDir: sharedBusDir,
    handlers: {
      async listTargets() {
        directoryReads++;
        return [
          {
            id: 'uu:loopback-1',
            kind: 'remote-desktop',
            label: 'Loopback Remote Desktop',
            platform: 'win32',
            online: true,
            takeoverActive: false,
            controlledBy: 'agent',
            dimensions: { width: 1280, height: 720, scaleFactor: 1 },
            capabilities: ['screenshot', 'click', 'move', 'type', 'key', 'takeover'],
          },
        ];
      },
      async act(body) {
        legacyReceived.push(body);
        return { ok: true, executed: body.actions.length, results: body.actions.map((a) => ({ kind: a.kind, ok: true })) };
      },
      async takeover({ active }) {
        legacyReceived.push({ op: 'takeover', active });
        return { ok: true, takeoverActive: Boolean(active), controlledBy: active ? 'human' : 'agent' };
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
    settings: { driverBackend: 'legacy', deviceRuntimeFile: path.join(workDir, 'missing-runtime.json') },
  };
  await entryMod.activate(ctx);
  try {
    const diveAct = registeredTools.get('dive_act');
    const diveTargets = registeredTools.get('dive_targets');
    assert.equal(typeof diveAct, 'function');

    // 1) Offline native DeviceRuntime: MUST fail honestly with device_runtime_unavailable
    // and NEVER fall through to legacy kiki.cua.provider.v1 writes or fake takeover locks!
    const offlineToolRes = await diveAct({
      targetId: 'uu:loopback-1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, ctx);
    assert.equal(offlineToolRes.isError, true);
    assert.equal(JSON.parse(offlineToolRes.output).code, 'device_runtime_unavailable');

    const offlinePanelRes = await entryMod.handlePanelRequest('action', {
      targetId: 'uu:loopback-1',
      kind: 'click',
      x: 320,
      y: 240,
    }, ctx);
    assert.equal(offlinePanelRes.ok, false);
    assert.equal(offlinePanelRes.code, 'input_stream_required');

    const offlineTakeoverRes = await diveTargets({
      action: 'takeover',
      targetId: 'uu:loopback-1',
      takeoverActive: true,
    }, ctx);
    assert.equal(offlineTakeoverRes.isError, true);
    assert.equal(JSON.parse(offlineTakeoverRes.output).code, 'device_runtime_unavailable');
    assert.equal(legacyReceived.length, 0, 'Offline DeviceRuntime MUST deliver 0 writes to legacy kiki.cua.provider.v1');

    const noAuthority = await entryMod.handlePanelRequest('state', {}, ctx);
    assert.equal(noAuthority.code, 'device_runtime_unavailable');
    assert.equal(noAuthority.takeoverActive, undefined);
    assert.equal(noAuthority.snapshot, undefined);
    await entryMod.activate({ ...ctx, deviceRuntimeTransport: null });
    const targetId = 'uu:loopback-1';
    const selection = await diveTargets({ targetId, action: 'select' }, ctx);
    assert.equal(JSON.parse(selection.output).selectedTargetId, targetId);
    assert.ok(directoryReads > 0, 'The same provider must be reachable for discovery');
    const click = { kind: 'click', x: 320, y: 240 };
    for (const denied of [
      await entryMod.handlePanelRequest('action', { targetId, ...click }, ctx),
      await entryMod.handlePanelRequest('takeover', { targetId, active: true }, { ...ctx, ...panelContext }),
      JSON.parse((await diveAct({ targetId, actions: [click] }, ctx)).output),
      JSON.parse((await diveTargets({ targetId, action: 'takeover', takeoverActive: true }, ctx)).output),
    ]) {
      assert.equal(denied.ok, false);
      assert.ok(['device_runtime_unavailable', 'input_stream_required'].includes(denied.code));
    }
    assert.deepEqual(legacyReceived, []);

    // 2) Positive control: once DeviceRuntime transport is connected, entry.mjs delivers both tool & panel writes to DeviceRuntime
    const runtimeActs = [];
    const runtimeInstance = '11111111-1111-4111-8111-111111111111';
    const mockRuntimeTransport = {
      async exchange(env) {
        const req = env.request;
        if (req.op === 'handshake') {
          return {
            type: 'handshake_ack',
            payload: {
              protocol_version: 1,
              runtime_instance: runtimeInstance,
              pid: process.pid,
              capabilities: ['screen.dive_screen_v2', 'catalog.snapshot.l0', 'arbiter.physical_domains.v1', 'control.takeover.v1', 'control.human_preempt.v1'],
            },
          };
        }
        if (req.op === 'snapshot') {
          return {
            type: 'snapshot',
            payload: {
              runtime_instance: runtimeInstance,
              rev: 1,
              selected: 'uu-device:loopback-1',
              freshness: 'fresh',
              emergency_latched: false,
              emergency_epoch: 0,
              records: [{
                key: 'uu-device:loopback-1',
                aliases: ['uu:loopback-1'],
                kind: 'remote_desktop',
                label: 'Loopback Remote Desktop',
                presence: 'online',
                connection: { phase: 'ready', generation: 1 },
                caps: { supported: ['observe', 'click'], usable: ['observe', 'click'], blocked_by: {} },
                geometry: { rev: 1, source_px: [1280, 720], logical_px: [1280, 720], origin_px: [0, 0], dpi: 1 },
                control: { holder: 'free', kind: 'soft', epoch: 1, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
              }],
            },
          };
        }
        if (req.op === 'human_preempt_begin' || req.op === 'human_gesture_end') {
          return {
            type: 'control_transition',
            payload: {
              target_key: req.target,
              domains: [],
              control: { holder: 'human', kind: 'soft', epoch: 2, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
              emergency_latched: false,
              emergency_epoch: 0,
              revoked_epoch: 2,
              released_adapters: [],
              cleanup_unconfirmed: [],
            },
          };
        }
        if (req.op === 'act') {
          runtimeActs.push({ actor_origin: req.actor_origin ?? null, envelope: req.envelope });
          return {
            type: 'act_receipt',
            payload: {
              call_id: req.envelope.call_id,
              delivery_status: 'executed_with_evidence',
              outcome: 'executed',
              completed_steps: req.envelope.steps.length,
              deduplicated: false,
            },
          };
        }
        throw new Error(`Unexpected op: ${req.op}`);
      },
      subscribeScreen: screenFixture,
      async dispose() {},
    };
    await entryMod.activate({ ...ctx, deviceRuntimeTransport: mockRuntimeTransport, deviceHostToken: 'host-tok-p201' });

    const onlineToolRes = await diveAct({
      targetId: 'uu:loopback-1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, ctx);
    assert.equal(Boolean(onlineToolRes.isError), false, onlineToolRes.output);
    assert.equal(runtimeActs.length, 1);
    assert.equal(runtimeActs[0].actor_origin, 'agent');

    const client = await inputClient(entryMod, { ...ctx, ...panelContext }, null, 'uu-device:loopback-1');
    const onlinePanelRes = await client.send({ kind: 'click', x: 320, y: 240 });
    assert.equal(onlinePanelRes.ok, true, JSON.stringify(onlinePanelRes));
    assert.equal(runtimeActs.length, 2);
    assert.equal(runtimeActs[1].actor_origin, 'human');
    assert.equal(legacyReceived.length, 0, 'Online DeviceRuntime MUST still deliver 0 writes to legacy kiki.cua.provider.v1');
  } finally {
    await entryMod.deactivate();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('P2-04: auto-mode SoM and window reads use available drivers, writes require the runtime', async () => {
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

    const winList = JSON.parse((await autoService.executeTool('dive_windows', { action: 'list' }, { settings: { driverBackend: 'auto' } })).output);
    assert.equal(winList.ok, true);
    assert.ok(winList.windows[0].bounds && winList.windows[0].dpi);
    assert.equal(rustCalls.filter((c) => c.method === 'listWindows').length, 0);

    const winFocus = JSON.parse((await autoService.executeTool('dive_windows', { action: 'focus', hwnd: '0x1042A', pinTarget: true }, { settings: { driverBackend: 'auto' } })).output);
    assert.equal(winFocus.code, 'device_runtime_unavailable');

    const winRestore = JSON.parse((await autoService.executeTool('dive_windows', { action: 'restore', hwnd: '0x1042A' }, { settings: { driverBackend: 'auto' } })).output);
    assert.equal(winRestore.code, 'device_runtime_unavailable');
    assert.equal(rustCalls.filter((c) => c.method === 'restoreWindow').length, 0);

    const winObs = await autoService.executeTool('dive_observe', { targetId: 'local:window:0x1042A' }, { settings: { driverBackend: 'auto' } });
    assert.equal(Boolean(winObs.isError), false, JSON.stringify(winObs));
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
    assert.equal(JSON.parse(strictClip.output).code, 'device_runtime_unavailable');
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

test('Real binary E2E: cua-kiki-bridge (no-resident embedded vs isolated DryRun IPC resident) and kikidive CLI error projection', {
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
    assert.equal(JSON.parse(dryAct.output).code, 'device_runtime_unavailable');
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

  } finally {
    if (daemon && daemon.exitCode === null) {
      try { daemon.kill(); } catch {}
      await new Promise((r) => setTimeout(r, 200));
    }
    await rm(workDir, { recursive: true, force: true });
  }
});
