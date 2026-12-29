import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import { mkdir, mkdtemp, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { PassThrough } from 'node:stream';
import test from 'node:test';

import {
  DIVE_SETTINGS_SCHEMA,
  definitions,
  normalizeDiveSettings,
  validateDiveRunArgs,
  validateOperatorControlArgs,
} from '../lib/definitions.mjs';
import { runDiveCli } from '../lib/dive-cli.mjs';
import { createDiveService } from '../lib/dive-service.mjs';
import { createSyntheticSurfacePng } from '../lib/png-utils.mjs';
import { createRustBridge } from '../lib/rust-bridge.mjs';

const SAMPLE_PNG_BASE64 = createSyntheticSurfacePng(320, 200).toString('base64');

function toolDef(name) {
  const def = definitions.find((entry) => entry.name === name);
  assert.ok(def, `missing tool definition: ${name}`);
  return def;
}

async function makeWorkDir(prefix) {
  return mkdtemp(path.join(os.tmpdir(), `kiki-dive-gate-purge-${prefix}-`));
}

async function makeEmptyCandidateEnv(workDir) {
  const delimiter = process.platform === 'win32' ? ';' : ':';
  const dirs = [];
  for (let i = 0; i < 10; i += 1) {
    const dir = path.join(workDir, `empty-path-${i}`);
    await mkdir(dir, { recursive: true });
    dirs.push(dir);
  }
  const homeDir = path.join(workDir, 'empty-home');
  const repoRoot = path.join(workDir, 'empty-repo');
  await mkdir(homeDir, { recursive: true });
  await mkdir(repoRoot, { recursive: true });
  return {
    env: { PATH: dirs.join(delimiter) },
    homeDir,
    repoRoot,
  };
}

function createRecordingLocalDriver() {
  const captures = [];
  return {
    captures,
    async listMonitors() {
      return {
        monitors: [{
          id: 'local:monitor-0',
          deviceName: 'DISPLAY1',
          primary: true,
          bounds: { x: 0, y: 0, width: 1920, height: 1080 },
          dpiX: 96,
          scaleFactor: 1,
        }],
        virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
        cursor: { x: 120, y: 80 },
      };
    },
    async listWindows() {
      return { windows: [] };
    },
    async getCursorPos() {
      return { x: 120, y: 80 };
    },
    async capture(params) {
      captures.push(params);
      return {
        imageBase64: SAMPLE_PNG_BASE64,
        imageSize: { width: 320, height: 200 },
        logicalSize: { width: 1920, height: 1080 },
        targetOrigin: { x: 0, y: 0 },
        cursor: { x: 120, y: 80 },
        foregroundWindow: { hwnd: '0x100', title: 'Workspace', processName: 'app.exe', pid: 1000, dpi: 96 },
        accessibility: [],
      };
    },
    async releaseAllInputs() {
      return { ok: true };
    },
    async dispose() {},
  };
}

function createFakeCliChild({ succeed }) {
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const child = new EventEmitter();
  child.stdout = stdout;
  child.stderr = stderr;
  child.killed = false;
  child.kill = () => {
    child.killed = true;
    setImmediate(() => child.emit('close', null, 'SIGTERM'));
    return true;
  };
  if (succeed) {
    setImmediate(() => {
      stdout.write(`${JSON.stringify({ ok: true, completed: true, summary: 'done' })}\n`);
      stdout.end();
      setImmediate(() => child.emit('close', 0, null));
    });
  }
  return child;
}

test('normalizeDiveSettings allows non-negative defaultMaxWidth and never couples threshold/deadband to autoYield', () => {
  assert.equal(normalizeDiveSettings({ defaultMaxWidth: 0 }).defaultMaxWidth, 0);
  assert.equal(normalizeDiveSettings({ defaultMaxWidth: 7680 }).defaultMaxWidth, 7680);
  assert.equal(normalizeDiveSettings({}).defaultMaxWidth, 1280);
  assert.equal(normalizeDiveSettings({ defaultMaxWidth: null }).defaultMaxWidth, 1280);
  assert.equal(normalizeDiveSettings({ defaultMaxWidth: '' }).defaultMaxWidth, 1280);

  const big = normalizeDiveSettings({ autoYield: true, deadbandPx: 5000 });
  assert.equal(big.autoYield, true);
  assert.equal(big.takeoverThresholdPx, 5000);
  assert.equal(big.effectiveTakeoverThresholdPx, 5000);

  const deadbandOnly = normalizeDiveSettings({ deadbandPx: 5000 });
  assert.equal(deadbandOnly.autoYield, false, 'deadbandPx alone must not enable autoYield');
  assert.equal(deadbandOnly.takeoverThresholdPx, 0);
  assert.equal(deadbandOnly.effectiveTakeoverThresholdPx, 0);

  const thresholdOnly = normalizeDiveSettings({ takeoverThresholdPx: 120 });
  assert.equal(thresholdOnly.autoYield, false, 'takeoverThresholdPx alone must not enable autoYield');
  assert.equal(thresholdOnly.takeoverThresholdPx, 0);
  assert.equal(thresholdOnly.effectiveTakeoverThresholdPx, 0);

  const explicitFalse = normalizeDiveSettings({ autoYield: false, takeoverThresholdPx: 120, deadbandPx: 5000 });
  assert.equal(explicitFalse.autoYield, false);
  assert.equal(explicitFalse.effectiveTakeoverThresholdPx, 0);

  const defaultThreshold = normalizeDiveSettings({ autoYield: true });
  assert.equal(defaultThreshold.autoYield, true);
  assert.equal(defaultThreshold.effectiveTakeoverThresholdPx, 48);

  const legacyAlias = normalizeDiveSettings({ autoYield: true, takeoverThresholdPx: 72 });
  assert.equal(legacyAlias.autoYield, true);
  assert.equal(legacyAlias.takeoverThresholdPx, 72);
});

test('definitions schemas expose no narrow numeric upper caps and allow 0 for width/height/limit/timeoutMs', () => {
  const settingsMaxWidth = DIVE_SETTINGS_SCHEMA.schema.properties.defaultMaxWidth;
  assert.equal(settingsMaxWidth.minimum, undefined);
  assert.equal(settingsMaxWidth.maximum, undefined);
  assert.match(settingsMaxWidth.description, /0 means native resolution/);
  assert.match(settingsMaxWidth.localizations['zh-CN'].description, /0 表示原始分辨率/);
  assert.doesNotMatch(settingsMaxWidth.description, /640\.\.3840/);

  const observe = toolDef('dive_observe').parameters.properties;
  assert.equal(observe.maxWidth.minimum, 0);
  assert.equal(observe.maxWidth.maximum, undefined);
  assert.equal(observe.maxWidth.default, 1280);
  assert.equal(observe.maxHeight.minimum, 0);
  assert.equal(observe.maxHeight.maximum, undefined);
  assert.equal(observe.maxHeight.default, undefined);

  const control = toolDef('dive_control').parameters.properties;
  assert.equal(control.limit.minimum, 0);
  assert.equal(control.limit.maximum, undefined);

  const run = toolDef('dive_run').parameters.properties;
  assert.equal(run.timeoutMs.minimum, 0);
  assert.equal(run.timeoutMs.maximum, undefined);
  assert.equal(run.timeoutMs.default, 180000);

  for (const timeoutMs of [0, 1200000, 900000]) {
    const res = validateDiveRunArgs({ prompt: 'inspect window', timeoutMs });
    assert.equal(res.ok, true, `timeoutMs=${timeoutMs} must be accepted`);
    assert.equal(res.args.timeoutMs, timeoutMs);
  }
  for (const timeoutMs of [-1, 1.5, '5000']) {
    const res = validateDiveRunArgs({ prompt: 'inspect window', timeoutMs });
    assert.equal(res.ok, false, `timeoutMs=${JSON.stringify(timeoutMs)} must be rejected`);
  }
});

test('validateOperatorControlArgs accepts limit:0 across discover/list/inspect/status and rejects negative/non-integer', () => {
  const sid = '10000000-0000-4000-8000-000000000001';
  const tid = '20000000-0000-4000-8000-000000000002';
  const valid = [
    { op: 'discover', scope: 'summary', limit: 0 },
    { op: 'list', limit: 0 },
    { op: 'inspect', session_id: sid, limit: 0 },
    { op: 'status', task_id: tid, limit: 0 },
    { op: 'status', session_id: sid, limit: 0 },
  ];
  for (const args of valid) {
    const res = validateOperatorControlArgs(args);
    assert.equal(res.ok, true, `must accept ${JSON.stringify(args)}: ${res.detail || ''}`);
    assert.equal(res.control.limit, 0);
  }
  const invalid = [
    { op: 'discover', scope: 'summary', limit: -1 },
    { op: 'discover', scope: 'summary', limit: 1.5 },
    { op: 'list', limit: -1 },
    { op: 'list', limit: 1.5 },
    { op: 'inspect', session_id: sid, limit: -1 },
    { op: 'inspect', session_id: sid, limit: 1.5 },
    { op: 'status', task_id: tid, limit: -1 },
    { op: 'status', task_id: tid, limit: 1.5 },
  ];
  for (const args of invalid) {
    const res = validateOperatorControlArgs(args);
    assert.equal(res.ok, false, `must reject ${JSON.stringify(args)}`);
    assert.match(res.detail, /non-negative safe integer/);
  }
});

test('dive_observe passes maxWidth 0 / 5120 and defaultMaxWidth 0 through without 240..3840 clamping', async () => {
  const workDir = await makeWorkDir('observe');
  const driver = createRecordingLocalDriver();
  const svc = createDiveService({
    localDriver: driver,
    dataDir: path.join(workDir, 'data'),
    env: { PATH: '' },
    homeDir: workDir,
  });
  try {
    const settings = { driverBackend: 'legacy', defaultMaxWidth: 1280 };

    const zeroRes = await svc.executeTool('dive_observe', { maxWidth: 0 }, { settings });
    assert.notEqual(zeroRes.isError, true, zeroRes.output);
    assert.equal(driver.captures.at(-1).maxWidth, 0, 'explicit maxWidth:0 must stay 0 (native resolution)');

    const wideRes = await svc.executeTool('dive_observe', { maxWidth: 5120 }, { settings });
    assert.notEqual(wideRes.isError, true, wideRes.output);
    assert.equal(driver.captures.at(-1).maxWidth, 5120, 'explicit maxWidth:5120 must not clamp to 3840');

    const defaultRes = await svc.executeTool('dive_observe', {}, {
      settings: { driverBackend: 'legacy', defaultMaxWidth: 0 },
    });
    assert.notEqual(defaultRes.isError, true, defaultRes.output);
    const lastCapture = driver.captures.at(-1);
    assert.equal(lastCapture.maxWidth, 0, 'defaultMaxWidth:0 must stay 0 (native resolution)');
    assert.equal(lastCapture.maxHeight, undefined);
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('missing bridge/CLI errors preserve full >12 searchedCandidates probe list', async () => {
  const workDir = await makeWorkDir('probe');
  try {
    const clean = await makeEmptyCandidateEnv(workDir);

    const svc = createDiveService({
      env: clean.env,
      homeDir: clean.homeDir,
      bridgeRepoRoot: clean.repoRoot,
      dataDir: path.join(workDir, 'data'),
    });
    try {
      const res = await svc.executeTool('dive_observe', {}, {
        settings: { driverBackend: 'rust-bridge' },
      });
      assert.equal(res.isError, true);
      const body = JSON.parse(res.output);
      assert.equal(body.code, 'bridge_binary_not_found');
      assert.ok(Array.isArray(body.searchedCandidates), 'expected searchedCandidates array');
      assert.ok(
        body.searchedCandidates.length > 12,
        `service missing-bridge error must keep >12 candidates, got ${body.searchedCandidates.length}`,
      );
    } finally {
      await svc.dispose();
    }

    const bridge = createRustBridge({
      binaryPath: '',
      env: clean.env,
      homeDir: clean.homeDir,
      repoRoot: clean.repoRoot,
    });
    try {
      await assert.rejects(
        () => bridge.status(),
        (err) => {
          assert.equal(err.code, 'bridge_binary_not_found');
          assert.ok(
            Array.isArray(err.searchedCandidates) && err.searchedCandidates.length > 12,
            `rust-bridge error must keep >12 candidates, got ${err?.searchedCandidates?.length}`,
          );
          return true;
        },
      );
    } finally {
      await bridge.dispose();
    }

    const cliRes = await runDiveCli({
      prompt: 'inspect window',
      binaryPath: '',
      env: clean.env,
      hostPlatform: process.platform,
      homeDir: clean.homeDir,
      repoRoot: clean.repoRoot,
    });
    assert.equal(cliRes.ok, false);
    assert.equal(cliRes.code, 'cli_binary_not_found');
    assert.ok(
      Array.isArray(cliRes.searchedCandidates) && cliRes.searchedCandidates.length > 12,
      `runDiveCli missing-CLI error must keep >12 candidates, got ${cliRes?.searchedCandidates?.length}`,
    );
    assert.equal(cliRes.expectedBinaries.includes('kikidive'), true);
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('runDiveCli treats timeoutMs 0 as unlimited and passes large positive timeoutMs without clamping', async () => {
  const realSetTimeout = globalThis.setTimeout;
  const scheduledDelays = [];
  globalThis.setTimeout = (fn, ms, ...args) => {
    scheduledDelays.push(ms);
    const timer = realSetTimeout(fn, ms, ...args);
    timer.unref?.();
    return timer;
  };
  const runWithFakeChild = (timeoutMs, { succeed }) => runDiveCli({
    prompt: 'inspect window',
    binaryPath: 'fake-cli',
    hostPlatform: 'linux',
    exists: () => true,
    stat: () => ({ isFile: () => true }),
    timeoutMs,
    spawnProcess: () => createFakeCliChild({ succeed }),
  });

  try {
    scheduledDelays.length = 0;
    const unlimited = await runWithFakeChild(0, { succeed: true });
    assert.equal(unlimited.ok, true, JSON.stringify(unlimited));
    assert.deepEqual(scheduledDelays, [], 'timeoutMs 0 must not schedule a timer');

    scheduledDelays.length = 0;
    const long = await runWithFakeChild(900000, { succeed: true });
    assert.equal(long.ok, true, JSON.stringify(long));
    assert.ok(scheduledDelays.includes(900000), `expected un-clamped 900000ms timer, got ${JSON.stringify(scheduledDelays)}`);
    assert.equal(scheduledDelays.includes(600000), false, 'timeoutMs must not clamp to 600000');

    scheduledDelays.length = 0;
    const startedAt = Date.now();
    const tiny = await runWithFakeChild(5, { succeed: false });
    const elapsedMs = Date.now() - startedAt;
    assert.equal(tiny.ok, false);
    assert.equal(tiny.code, 'dive_run_timeout');
    assert.equal(tiny.timeoutMs, 5, 'small positive timeoutMs must not clamp up to 1000');
    assert.ok(elapsedMs < 500, `timeoutMs=5 should fire promptly, took ${elapsedMs}ms`);
  } finally {
    globalThis.setTimeout = realSetTimeout;
  }
});
