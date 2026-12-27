import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { createCuaService } from '../../integrations/kiki-cua/lib/cua-service.mjs';
import { definitions } from '../../integrations/kiki-cua/lib/definitions.mjs';
import { CUA_PROVIDER_PROTOCOL, createCuaProviderServer, writeProviderLeaseAtomically } from '../../integrations/kiki-cua/lib/provider-bus.mjs';
import { createRustBridge, resolveRustBridgeBinaryPath } from '../../integrations/kiki-cua/lib/rust-bridge.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '../..');
const bridgeBinary = resolveRustBridgeBinaryPath({ env: process.env, repoRoot });

test('real Node kiki-cua <-> compiled cua-kiki-bridge E2E: policy sync, lock/strict gates, passive preview, capabilities, zero grounding', async (t) => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);

  // Confirm strict 4-tool surface (3 inline + 1 deferred)
  assert.deepEqual(
    definitions.map((d) => [d.name, d.disclosure]),
    [
      ['cua_targets', 'inline'],
      ['cua_observe', 'inline'],
      ['cua_act', 'inline'],
      ['cua_windows', 'deferred'],
    ],
  );

  // Local HTTP counter server to prove W12-07 (0 external model requests even with legacy groundingEndpoint + label)
  let groundingHits = 0;
  const groundingServer = http.createServer((req, res) => {
    groundingHits += 1;
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ choices: [{ message: { content: '{"x":500,"y":500}' } }] }));
  });
  await new Promise((resolve) => groundingServer.listen(0, '127.0.0.1', resolve));
  const groundingPort = groundingServer.address().port;

  const workDir = await mkdtemp(path.join(os.tmpdir(), 'wu12-real-bridge-e2e-'));
  let sharedBridge = null;
  const service = createCuaService({
    env: {
      KIKI_CUA_BUS_DIR: path.join(workDir, 'empty-bus'),
      RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary,
    },
    dataDir: path.join(workDir, 'state'),
    rustBridgeFactory: ({ binaryPath }) => {
      sharedBridge = createRustBridge({
        binaryPath,
        embedded: true,
        idleTimeoutMs: 0,
      });
      return sharedBridge;
    },
  });
  const settingsCtx = {
    settings: {
      localDriverBackend: 'rust-bridge',
      bridgeBinaryPath: bridgeBinary,
      operationMode: 'preferred',
      autoYield: false,
      groundingEndpoint: `http://127.0.0.1:${groundingPort}/v1`,
      groundingModel: 'legacy-grounding-vlm',
    },
  };

  t.after(async () => {
    await service.dispose();
    await new Promise((resolve) => groundingServer.close(resolve));
    await rm(workDir, { recursive: true, force: true });
  });

  // 1. Panel state + honest capabilities + humanPanelToken privacy (W12-01, W12-06)
  const panelState = await service.handlePanelRequest('state', {}, settingsCtx);
  assert.equal(panelState.ok, true);
  assert.equal(panelState.driverBackend, 'rust-bridge');
  assert.equal(panelState.coexistence.operationMode, 'preferred');
  assert.equal(panelState.coexistence.autoYield, false);
  assert.equal(panelState.coexistence.takeoverThresholdPx, 0);
  const primaryTarget = panelState.targets.find((item) => item.id === 'local:primary');
  assert.ok(primaryTarget);
  assert.equal(primaryTarget.capabilities.includes('som'), false);
  assert.equal(primaryTarget.capabilities.includes('clipboard'), false);
  assert.ok(sharedBridge);
  const readyInfo = sharedBridge.getReadyInfo();
  assert.ok(readyInfo && !('humanPanelToken' in readyInfo), 'humanPanelToken must never leak via getReadyInfo()');

  // 2. W12-05: listMonitors, getCursorPos, and panel preview must NOT advance session.observation_id
  const statusInitial = await sharedBridge.status();
  assert.equal(statusInitial.session.observation_id, null);
  await sharedBridge.listMonitors();
  await sharedBridge.getCursorPos();
  const previewFrame = await service.handlePanelRequest('frame', { targetId: 'local:primary', maxWidth: 320, maxHeight: 200 }, settingsCtx);
  assert.equal(previewFrame.ok, true);
  assert.match(previewFrame.dataUrl, /^data:image\/png;base64,/);
  const statusAfterPreview = await sharedBridge.status();
  assert.equal(statusAfterPreview.session.observation_id, null, 'passive preview/monitors/cursor must not advance observation_id');

  // 3. Explicit cua_observe advances execution observation_id once, and subsequent passive probes keep it unchanged
  const obsRes = await service.executeTool('cua_observe', {
    targetId: 'local:primary',
    maxWidth: 640,
    maxHeight: 400,
    overlay: 'none',
  }, { ...settingsCtx, imageIn: true });
  assert.ok(!obsRes.isError, `cua_observe failed: ${JSON.stringify(obsRes)}`);
  assert.equal(obsRes.output.length, 2);
  const obsMeta = JSON.parse(obsRes.output[0].text);
  assert.equal(obsMeta.ok, true);
  assert.ok(obsMeta.imageSize.width > 0 && obsMeta.imageSize.width <= 640);
  assert.match(obsRes.output[1].imageUrl.url, /^data:image\/png;base64,/);

  const statusAfterObserve = await sharedBridge.status();
  assert.equal(statusAfterObserve.session.observation_id, 1);
  await sharedBridge.listMonitors();
  await sharedBridge.getCursorPos();
  await service.handlePanelRequest('frame', { targetId: 'local:primary', maxWidth: 320, maxHeight: 200 }, settingsCtx);
  const statusAfterSecondPreview = await sharedBridge.status();
  assert.equal(statusAfterSecondPreview.session.observation_id, 1, 'preview after observe must preserve action observation_id');

  // 4. W12-06: unsupported overlay=som / window capture rejected honestly
  await assert.rejects(
    () => sharedBridge.capture({ overlay: 'som' }),
    (err) => err && (err.rpcCode === -32004 || /unsupported/i.test(err.message)),
  );
  await assert.rejects(
    () => sharedBridge.capture({ hwnd: '0x1234' }),
    (err) => err && (err.rpcCode === -32004 || /unsupported/i.test(err.message)),
  );

  // 5. W12-01: Policy sync to real Rust bridge + readback on same bridge + background_strict denies focus & shared act
  const strictCtx = {
    settings: {
      ...settingsCtx.settings,
      operationMode: 'background_strict',
      autoYield: true,
      takeoverThresholdPx: 77,
    },
  };
  const strictState = await service.handlePanelRequest('state', {}, strictCtx);
  assert.equal(strictState.coexistence.operationMode, 'background_strict');
  assert.equal(strictState.coexistence.autoYield, true);
  assert.equal(strictState.coexistence.takeoverThresholdPx, 77);
  const bridgeStatusStrict = await sharedBridge.status();
  assert.equal(bridgeStatusStrict.coexistence.operation_mode, 'background_strict');
  assert.equal(bridgeStatusStrict.coexistence.auto_yield, true);
  assert.equal(bridgeStatusStrict.coexistence.deadband_px, 77);

  // Direct bridge focusWindow & mouseClick rejected under background_strict (zero write)
  await assert.rejects(
    () => sharedBridge.focusWindow('0x1234'),
    (err) => err && (err.code === 'background_strict_denied' || err.rpcCode === -32005),
  );
  await assert.rejects(
    () => sharedBridge.mouseClick({ screenX: 10, screenY: 10 }),
    (err) => err && (err.code === 'background_strict_denied' || err.rpcCode === -32005),
  );

  // Service-level cua_windows(focus) and cua_act with legacy groundingEndpoint + label also rejected with 0 model requests (W12-01 + W12-07)
  const winListStrict = await service.executeTool('cua_windows', { action: 'list' }, strictCtx);
  assert.ok(!winListStrict.isError);
  const winFocusStrict = await service.executeTool('cua_windows', { action: 'focus', hwnd: '0x1234' }, strictCtx);
  assert.equal(winFocusStrict.isError, true);
  assert.equal(JSON.parse(winFocusStrict.output).code, 'background_strict_denied');

  const actStrictWithLabel = await service.executeTool('cua_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500, label: 'Submit' }],
    observeAfter: false,
  }, strictCtx);
  assert.equal(actStrictWithLabel.isError, true);
  assert.equal(JSON.parse(actStrictWithLabel.output).code, 'background_strict_denied');
  assert.equal(groundingHits, 0, 'Form A plugin must issue 0 external grounding requests');

  // Restore preferred mode before takeover tests
  await service.handlePanelRequest('state', {}, settingsCtx);
  const bridgeStatusPreferred = await sharedBridge.status();
  assert.equal(bridgeStatusPreferred.coexistence.operation_mode, 'preferred');
  assert.equal(bridgeStatusPreferred.coexistence.auto_yield, false);
  assert.equal(bridgeStatusPreferred.coexistence.deadband_px, 0);

  // 6. W12-01 + W12-05: Manual takeover lock -> list & frame allowed without advancing observation_id, focus & act denied, release restores
  const lockRes = await service.handlePanelRequest('takeover', {
    targetId: 'local:primary',
    active: true,
    reason: 'E2E manual lock',
  }, settingsCtx, { fromHumanPanel: true });
  assert.equal(lockRes.ok, true);
  assert.equal(lockRes.takeoverActive, true);

  const lockedFrame = await service.handlePanelRequest('frame', { targetId: 'local:primary', maxWidth: 320, maxHeight: 200 }, settingsCtx);
  assert.equal(lockedFrame.ok, true);
  const lockedWinList = await service.executeTool('cua_windows', { action: 'list' }, settingsCtx);
  assert.ok(!lockedWinList.isError);
  const statusWhileLocked = await sharedBridge.status();
  assert.equal(statusWhileLocked.session.state, 'terminated');
  assert.equal(
    statusWhileLocked.session.observation_id,
    null,
    'stop invalidates pre-stop observation (W01-07) and locked preview must not advance observation_id',
  );

  const deniedFocus = await service.executeTool('cua_windows', { action: 'focus', hwnd: '0x1234' }, settingsCtx);
  assert.equal(deniedFocus.isError, true);
  assert.equal(JSON.parse(deniedFocus.output).code, 'human_takeover_active');
  await assert.rejects(
    () => sharedBridge.focusWindow('0x1234'),
    (err) => err && (err.rpcCode === -32002 || /blocked|terminated/i.test(err.message)),
  );

  const deniedAct = await service.executeTool('cua_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500, label: 'Submit' }],
    observeAfter: false,
    overrideHumanTakeover: true,
  }, settingsCtx);
  assert.equal(deniedAct.isError, true);
  assert.equal(JSON.parse(deniedAct.output).code, 'human_takeover_active');
  assert.equal(groundingHits, 0);

  const unlockRes = await service.handlePanelRequest('takeover', {
    targetId: 'local:primary',
    active: false,
  }, settingsCtx, { fromHumanPanel: true });
  assert.equal(unlockRes.ok, true);
  assert.equal(unlockRes.takeoverActive, false);
  const statusAfterUnlock = await sharedBridge.status();
  assert.equal(statusAfterUnlock.session.state, 'ready');

  // 7. W12-01 R2: Out-of-band core stop must project to panel state and ordinary tool cannot unlock
  await sharedBridge.stop({ reason: 'out_of_band_stop' });
  const oobStatus = await sharedBridge.status();
  assert.equal(oobStatus.session.state, 'terminated');

  const stateAfterOobStop = await service.handlePanelRequest('state', {}, settingsCtx);
  assert.equal(stateAfterOobStop.ok, true);
  assert.equal(stateAfterOobStop.takeoverActive, true);
  assert.equal(stateAfterOobStop.controlledBy, 'human');
  assert.equal(stateAfterOobStop.sessionState, 'terminated');

  const ordinaryUnlock = await service.executeTool('cua_targets', {
    action: 'takeover',
    targetId: 'local:primary',
    takeoverActive: false,
  }, settingsCtx);
  assert.equal(ordinaryUnlock.isError, true);
  assert.equal(JSON.parse(ordinaryUnlock.output).code, 'human_takeover_active');
  assert.equal((await sharedBridge.status()).session.state, 'terminated');

  // Direct bridge resume without panel token is also refused
  await assert.rejects(
    () => sharedBridge.resume(),
    (err) => err && (err.rpcCode === -32002 || /blocked|terminated|human_takeover/i.test(err.message)),
  );
  assert.equal((await sharedBridge.status()).session.state, 'terminated');

  // Trusted panel resume restores core to ready
  const panelRestore = await service.handlePanelRequest('takeover', {
    targetId: 'local:primary',
    active: false,
  }, settingsCtx, { fromHumanPanel: true });
  assert.equal(panelRestore.ok, true);
  assert.equal(panelRestore.takeoverActive, false);
  assert.equal((await sharedBridge.status()).session.state, 'ready');

  // 8. W12-02 R2: Mid-batch takeover + handback permanently invalidates old [wait, hold_key] batch
  const batchPromise = service.executeTool('cua_act', {
    targetId: 'local:primary',
    actions: [
      { kind: 'wait', durationMs: 1200 },
      { kind: 'hold_key', key: 'a', durationMs: 100 },
    ],
    observeAfter: false,
  }, settingsCtx);
  await new Promise((resolve) => setTimeout(resolve, 60));
  const midLock = await service.handlePanelRequest('takeover', {
    targetId: 'local:primary',
    active: true,
    reason: 'mid-batch-interrupt',
  }, settingsCtx, { fromHumanPanel: true });
  assert.equal(midLock.ok, true);
  await new Promise((resolve) => setTimeout(resolve, 40));
  const midUnlock = await service.handlePanelRequest('takeover', {
    targetId: 'local:primary',
    active: false,
  }, settingsCtx, { fromHumanPanel: true });
  assert.equal(midUnlock.ok, true);

  const staleBatchRes = await batchPromise;
  assert.equal(staleBatchRes.isError, true);
  const staleBatchPayload = JSON.parse(staleBatchRes.output);
  assert.equal(staleBatchPayload.ok, false);
  assert.equal(staleBatchPayload.code, 'batch_superseded_by_takeover');
  assert.equal(staleBatchPayload.executed, 0);

  // 9. W12-06 R2: Non-existent local:window:0x0 and real bridge windows without bounds refuse writes
  const missingWinAct = await service.executeTool('cua_act', {
    targetId: 'local:window:0x0',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, settingsCtx);
  assert.equal(missingWinAct.isError, true);
  const missingWinPayload = JSON.parse(missingWinAct.output);
  assert.equal(missingWinPayload.ok, false);
  assert.equal(missingWinPayload.code, 'target_not_found');
  assert.equal(missingWinPayload.executed, 0);
  const winListForBounds = JSON.parse((await service.executeTool('cua_windows', { action: 'list' }, settingsCtx)).output);
  if (winListForBounds.windows.length > 0) {
    const sampleWin = winListForBounds.windows[0];
    assert.equal(sampleWin.bounds, undefined, 'real rust-bridge listWindows omits bounds');
    const winTargetId = `local:window:${sampleWin.hwnd}`;
    const actUnboundedWin = await service.executeTool('cua_act', {
      targetId: winTargetId,
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, settingsCtx);
    assert.equal(actUnboundedWin.isError, true);
    assert.equal(JSON.parse(actUnboundedWin.output).code, 'window_target_not_writable');
  }
});

test('W12-03 real compiled cua-kiki-bridge: cross-process OS domain lock enforces max concurrency=1 across two services and rejects when terminated', async (t) => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'wu12-r2-dual-host-'));
  const lockDir = path.join(workDir, 'locks');
  const busDir = path.join(workDir, 'bus');
  await mkdir(lockDir, { recursive: true });
  await mkdir(busDir, { recursive: true });

  const providerToken = 'r2-isolated-secret-token-2026';
  let inFlight = 0;
  let maxInFlight = 0;
  const receivedBodies = [];

  const providerServer = http.createServer(async (req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.headers.authorization !== `Bearer ${providerToken}`) {
      res.writeHead(401, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: false, code: 'unauthorized' }));
      return;
    }
    if (req.method === 'GET' && url.pathname === '/v1/targets') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({
        ok: true,
        targets: [{
          id: 'remote:r2-isolated',
          label: 'R2 Isolated Remote',
          platform: 'linux',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1000, height: 1000, scaleFactor: 1, dpi: 96 },
          capabilities: ['screenshot', 'click', 'move', 'type', 'key', 'takeover'],
        }],
      }));
      return;
    }
    if (req.method === 'POST' && url.pathname === '/v1/act') {
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const body = JSON.parse(Buffer.concat(chunks).toString('utf8'));
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      receivedBodies.push(body);
      await new Promise((resolve) => setTimeout(resolve, 350));
      inFlight -= 1;
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({
        ok: true,
        targetId: body.targetId,
        executed: body.actions.length,
        results: body.actions.map((a) => ({ kind: a.kind, ok: true })),
      }));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => providerServer.listen(0, '127.0.0.1', resolve));
  const providerPort = providerServer.address().port;

  await writeProviderLeaseAtomically(busDir, {
    protocol: CUA_PROVIDER_PROTOCOL,
    providerId: 'r2-isolated-provider',
    endpoint: `http://127.0.0.1:${providerPort}`,
    authToken: providerToken,
    pid: process.pid,
    updatedAtMs: Date.now(),
    ttlMs: 30_000,
    capabilities: ['screenshot', 'click', 'move', 'type', 'key', 'takeover'],
  });

  const envA = { ...process.env, KIKI_CUA_BUS_DIR: busDir, RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };
  const envB = { ...process.env, KIKI_CUA_BUS_DIR: busDir, RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };

  let bridgeA = null;
  let bridgeB = null;
  const serviceA = createCuaService({
    env: envA,
    dataDir: path.join(workDir, 'state-a'),
    rustBridgeFactory: ({ binaryPath }) => {
      bridgeA = createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: envA });
      return bridgeA;
    },
  });
  const serviceB = createCuaService({
    env: envB,
    dataDir: path.join(workDir, 'state-b'),
    rustBridgeFactory: ({ binaryPath }) => {
      bridgeB = createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: envB });
      return bridgeB;
    },
  });

  const ctx = {
    settings: {
      localDriverBackend: 'rust-bridge',
      bridgeBinaryPath: bridgeBinary,
      operationMode: 'preferred',
      autoYield: false,
    },
  };

  t.after(async () => {
    await serviceA.dispose();
    await serviceB.dispose();
    await new Promise((resolve) => providerServer.close(resolve));
    await rm(workDir, { recursive: true, force: true });
  });

  // Warm up both independent bridge processes
  await serviceA.handlePanelRequest('state', {}, ctx);
  await serviceB.handlePanelRequest('state', {}, ctx);

  // Fire concurrent cua_act from two independent services/bridge processes to the exact same remote target
  const [resA, resB] = await Promise.allSettled([
    serviceA.executeTool('cua_act', {
      targetId: 'remote:r2-isolated',
      actions: [{ kind: 'click', x: 400, y: 400 }],
      observeAfter: false,
    }, ctx),
    serviceB.executeTool('cua_act', {
      targetId: 'remote:r2-isolated',
      actions: [{ kind: 'click', x: 300, y: 300 }],
      observeAfter: false,
    }, ctx),
  ]);

  const outcomes = [resA, resB].map((r) => (r.status === 'fulfilled' && !r.value?.isError ? 'ok' : 'rejected'));
  assert.equal(maxInFlight, 1, `Two independent processes targeting the same remote domain must never exceed maxInFlight=1 (got ${maxInFlight})`);
  assert.equal(outcomes.filter((o) => o === 'ok').length, 1, `Exactly one concurrent host should win the domain lock: ${JSON.stringify(outcomes)}`);
  assert.equal(outcomes.filter((o) => o === 'rejected').length, 1, `The contending host must be rejected while lock is held: ${JSON.stringify(outcomes)}`);
  assert.equal(receivedBodies.length, 1);

  // After release, the second host succeeds sequentially
  const followUp = await serviceB.executeTool('cua_act', {
    targetId: 'remote:r2-isolated',
    actions: [{ kind: 'click', x: 600, y: 600 }],
    observeAfter: false,
  }, ctx);
  assert.ok(!followUp.isError);
  assert.equal(receivedBodies.length, 2);
  assert.equal(maxInFlight, 1);

  // When bridge A is stopped (terminated), acquiring a new remote lease must be rejected Blocked
  await bridgeA.stop({ reason: 'local_stop_blocks_remote_lease' });
  await assert.rejects(
    () => bridgeA.acquireRemoteLease({
      clientId: 'after-stop',
      targetId: 'remote:r2-after-stop',
      ttlMs: 10_000,
    }),
    (err) => err && (err.rpcCode === -32002 || /blocked|terminated/i.test(err.message)),
  );
});

test('W12-03 real compiled cua-kiki-bridge: multi-domain leases do not overwrite and stale release cannot free new lease', async (t) => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);
  const lockDir = await mkdtemp(path.join(os.tmpdir(), 'wu12-r2-single-locks-'));
  const bridge = createRustBridge({
    binaryPath: bridgeBinary,
    embedded: true,
    idleTimeoutMs: 0,
    env: { ...process.env, RUSTCUA_LOCK_DIR: lockDir },
  });
  t.after(async () => {
    await bridge.dispose();
    await rm(lockDir, { recursive: true, force: true });
  });
  await bridge.warmup();

  // Acquire lease #1 on domain A
  const leaseA1 = await bridge.acquireRemoteLease({
    clientId: 'client-a1',
    targetId: 'v42:host-a:desktop',
    ttlMs: 20_000,
  });
  assert.equal(leaseA1.ok, true);
  const idA1 = leaseA1.lease.lease_id;
  assert.ok(Number.isSafeInteger(idA1), 'lease_id must stay inside JS safe integer precision');

  // Concurrent acquire on same domain A must fail Busy (NOT evict lease #1)
  await assert.rejects(
    () => bridge.acquireRemoteLease({
      clientId: 'client-a2',
      targetId: 'v42:host-a:desktop',
      ttlMs: 20_000,
    }),
    (err) => err && (err.rpcCode === -32001 || /busy/i.test(err.message)),
  );

  // Concurrent acquire on distinct domain B succeeds independently
  const leaseB1 = await bridge.acquireRemoteLease({
    clientId: 'client-b1',
    targetId: 'v42:host-b:desktop',
    ttlMs: 20_000,
  });
  assert.equal(leaseB1.ok, true);
  const idB1 = leaseB1.lease.lease_id;
  assert.ok(Number.isSafeInteger(idB1));
  assert.notEqual(idB1, idA1);

  // Release domain A with exact leaseId succeeds; then acquire A2
  const relA1 = await bridge.releaseRemoteLease({ leaseId: idA1, clientId: 'client-a1' });
  assert.equal(relA1.ok, true);
  assert.equal(relA1.released, true);

  const leaseA2 = await bridge.acquireRemoteLease({
    clientId: 'client-a2',
    targetId: 'v42:host-a:desktop',
    ttlMs: 20_000,
  });
  assert.equal(leaseA2.ok, true);
  const idA2 = leaseA2.lease.lease_id;
  assert.ok(Number.isSafeInteger(idA2));
  assert.notEqual(idA2, idA1);

  // Stale release with old idA1 must return released=false and leave idA2 intact
  const staleRel = await bridge.releaseRemoteLease({ leaseId: idA1, clientId: 'client-a1' });
  assert.equal(staleRel.ok, true);
  assert.equal(staleRel.released, false);

  // Domain A is still held by idA2, so a third acquire must still be Busy
  await assert.rejects(
    () => bridge.acquireRemoteLease({
      clientId: 'client-a3',
      targetId: 'v42:host-a:desktop',
      ttlMs: 20_000,
    }),
    (err) => err && (err.rpcCode === -32001 || /busy/i.test(err.message)),
  );

  // Cleanly release both active leases
  const relA2 = await bridge.releaseRemoteLease({ leaseId: idA2, clientId: 'client-a2' });
  assert.equal(relA2.released, true);
  const relB1 = await bridge.releaseRemoteLease({ leaseId: idB1, clientId: 'client-b1' });
  assert.equal(relB1.released, true);
});

test('W12-05 compiled cua-kiki-bridge --mode mcp --embedded: zero API keys, pure stdout, cancel & stop emit zero image frames', async () => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);

  const cleanEnv = { ...process.env };
  for (const key of Object.keys(cleanEnv)) {
    if (/(API_KEY|OPENAI|ANTHROPIC|GEMINI|DEEPSEEK|OPENROUTER)/i.test(key)) {
      delete cleanEnv[key];
    }
  }

  async function runMcpCancelScenario(mode) {
    const child = spawn(bridgeBinary, ['--mode', 'mcp', '--embedded'], {
      env: cleanEnv,
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    const exitPromise = new Promise((resolve) => child.once('exit', resolve));
    const stdoutLines = [];
    const stderrChunks = [];
    child.stderr.on('data', (chunk) => stderrChunks.push(chunk.toString('utf8')));
    const rl = createInterface({ input: child.stdout });
    const pendingWaiters = new Map();
    rl.on('line', (line) => {
      stdoutLines.push(line);
      const parsed = JSON.parse(line);
      const waiter = pendingWaiters.get(parsed.id);
      if (waiter) {
        pendingWaiters.delete(parsed.id);
        waiter(parsed);
      }
    });

    const waitForId = (id, timeoutMs = 8_000) => new Promise((resolve, reject) => {
      const existing = stdoutLines.map((l) => JSON.parse(l)).find((m) => m.id === id);
      if (existing) {
        resolve(existing);
        return;
      }
      const timer = setTimeout(() => reject(new Error(`Timed out waiting for MCP id=${id}`)), timeoutMs);
      pendingWaiters.set(id, (msg) => {
        clearTimeout(timer);
        resolve(msg);
      });
    });

    try {
      // Wait for ready status first (matching R1 reviewer's exact repro script)
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: 100, method: 'initialize', params: { protocolVersion: '2025-06-18', clientInfo: { name: 'wu12-e2e', version: '1' }, capabilities: {} } }) + '\n');
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: 101, method: 'tools/call', params: { name: 'session_status', arguments: {} } }) + '\n');
      const initMsg = await waitForId(100);
      assert.equal(initMsg.result.protocolVersion, '2025-06-18');
      const readyMsg = await waitForId(101);
      assert.equal(readyMsg.result.structuredContent.state, 'ready');

      // Burst: id=0 desktop_observe + id=1..35 session_status + cancel/stop + id=37 session_status
      let burst = '';
      burst += JSON.stringify({ jsonrpc: '2.0', id: 0, method: 'tools/call', params: { name: 'desktop_observe', arguments: {} } }) + '\n';
      for (let i = 1; i <= 35; i += 1) {
        burst += JSON.stringify({ jsonrpc: '2.0', id: i, method: 'tools/call', params: { name: 'session_status', arguments: {} } }) + '\n';
      }
      if (mode === 'cancelled') {
        burst += JSON.stringify({ jsonrpc: '2.0', method: 'notifications/cancelled', params: { requestId: 0, reason: 'user_cancelled' } }) + '\n';
      } else {
        burst += JSON.stringify({ jsonrpc: '2.0', id: 36, method: 'tools/call', params: { name: 'session_stop', arguments: {} } }) + '\n';
      }
      burst += JSON.stringify({ jsonrpc: '2.0', id: 37, method: 'tools/call', params: { name: 'session_status', arguments: {} } }) + '\n';
      child.stdin.write(burst);
      child.stdin.end();

      const exitCode = await Promise.race([
        exitPromise,
        new Promise((_, reject) => setTimeout(() => reject(new Error(`cua-kiki-bridge --mode mcp (${mode}) timed out`)), 15_000)),
      ]);
      assert.equal(exitCode, 0);

      const frames = stdoutLines.map((line) => JSON.parse(line));
      // Every single response must contain zero image blocks after cancel/stop
      for (const frame of frames) {
        const content = frame.result?.content;
        if (Array.isArray(content)) {
          for (const item of content) {
            assert.notEqual(item.type, 'image', `Mode "${mode}" emitted an image frame on id=${frame.id}!`);
          }
        }
      }
      const id0 = frames.find((f) => f.id === 0);
      assert.ok(id0, `Mode "${mode}" should return a lightweight error for id=0`);
      assert.ok(id0.error, `Mode "${mode}" id=0 must be an error, not a screenshot result`);
      assert.ok(JSON.stringify(id0).length < 1024, `Mode "${mode}" id=0 error must be lightweight`);

      const id33 = frames.find((f) => f.id === 33);
      assert.equal(id33?.error?.code, -32003, 'Overload item id=33 must be rejected with -32003');

      const id37 = frames.find((f) => f.id === 37);
      assert.equal(id37?.result?.structuredContent?.state, 'terminated');
      assert.equal(id37?.result?.structuredContent?.observation_id, null, 'Cancelled desktop_observe must not publish observation_id');
      assert.match(stderrChunks.join(''), /cua-kiki-bridge starting/);
    } finally {
      rl.close();
      if (child.exitCode === null && !child.killed) {
        child.kill();
      }
    }
  }

  await runMcpCancelScenario('cancelled');
  await runMcpCancelScenario('session_stop');

  // R2 W12-05: Cancelling a queued (pending) desktop_observe emits zero image and does not advance observation_id
  {
    const child = spawn(bridgeBinary, ['--mode', 'mcp', '--embedded'], {
      env: cleanEnv,
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    const exitPromise = new Promise((resolve) => child.once('exit', resolve));
    const stdoutLines = [];
    const rl = createInterface({ input: child.stdout });
    const pendingWaiters = new Map();
    rl.on('line', (line) => {
      stdoutLines.push(line);
      const parsed = JSON.parse(line);
      const waiter = pendingWaiters.get(parsed.id);
      if (waiter) {
        pendingWaiters.delete(parsed.id);
        waiter(parsed);
      }
    });
    const waitForId = (id, timeoutMs = 8_000) => new Promise((resolve, reject) => {
      const existing = stdoutLines.map((l) => JSON.parse(l)).find((m) => m.id === id);
      if (existing) { resolve(existing); return; }
      const timer = setTimeout(() => reject(new Error(`Timed out waiting for MCP id=${id}`)), timeoutMs);
      pendingWaiters.set(id, (msg) => { clearTimeout(timer); resolve(msg); });
    });

    try {
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: 99, method: 'tools/call', params: { name: 'session_status', arguments: {} } }) + '\n');
      const readyMsg = await waitForId(99);
      assert.equal(readyMsg.result.structuredContent.state, 'ready');

      // Exact R2 repro burst: id0 observe + id1 observe + cancelled(requestId=1) + id3 status
      const burst = [
        { jsonrpc: '2.0', id: 0, method: 'tools/call', params: { name: 'desktop_observe', arguments: { max_size: [72, 72] } } },
        { jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name: 'desktop_observe', arguments: { max_size: [72, 72] } } },
        { jsonrpc: '2.0', method: 'notifications/cancelled', params: { requestId: 1 } },
        { jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'session_status', arguments: {} } },
      ].map((m) => JSON.stringify(m)).join('\n') + '\n';
      child.stdin.write(burst);
      child.stdin.end();

      const exitCode = await Promise.race([
        exitPromise,
        new Promise((_, reject) => setTimeout(() => reject(new Error('pending cancel MCP test timed out')), 15_000)),
      ]);
      assert.equal(exitCode, 0);

      const frames = stdoutLines.map((l) => JSON.parse(l));
      const ids = frames.map((f) => f.id);
      assert.deepEqual(ids, [99, 0, 1, 3], 'FIFO order must be preserved');

      const id0 = frames.find((f) => f.id === 0);
      assert.ok(id0.result && Array.isArray(id0.result.content) && id0.result.content.some((c) => c.type === 'image'), 'id0 must complete normally with image');

      const id1 = frames.find((f) => f.id === 1);
      assert.ok(id1.error && id1.error.code === -32001, `Cancelled pending id1 must return -32001 error: ${JSON.stringify(id1)}`);
      assert.equal(id1.result, undefined, 'Cancelled pending id1 must emit zero image/result');

      const id3 = frames.find((f) => f.id === 3);
      assert.equal(id3.result.structuredContent.state, 'ready');
      assert.equal(id3.result.structuredContent.observation_id, 1, 'Cancelled pending id1 must not advance observation_id beyond 1');
    } finally {
      rl.close();
      if (child.exitCode === null && !child.killed) {
        child.kill();
      }
    }
  }
});

test('W12-02 real compiled cua-kiki-bridge: out-of-band stop + panel handback during slow discovery rejects old batch before step 1 (executed=0)', async (t) => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'wu12-pivot-w1202-slow-disc-'));
  const busDir = path.join(workDir, 'bus');
  const lockDir = path.join(workDir, 'locks');
  await mkdir(busDir, { recursive: true });
  await mkdir(lockDir, { recursive: true });

  let notifyDiscoveryStarted;
  const discoveryStarted = new Promise((resolve) => { notifyDiscoveryStarted = resolve; });
  let slowMode = false;

  const provider = await createCuaProviderServer({
    providerId: 'slow-disc-provider',
    busDir,
    handlers: {
      listTargets: async () => {
        if (slowMode) {
          notifyDiscoveryStarted();
          await new Promise((resolve) => setTimeout(resolve, 650));
        }
        return [];
      },
      observe: async () => { throw new Error('unused'); },
      act: async () => { throw new Error('unused'); },
      takeover: async () => ({ ok: true }),
    },
  });

  let sharedBridge = null;
  const bridgeEnv = { ...process.env, KIKI_CUA_BUS_DIR: busDir, RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };
  const service = createCuaService({
    env: bridgeEnv,
    dataDir: path.join(workDir, 'state'),
    rustBridgeFactory: ({ binaryPath }) => {
      sharedBridge = createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: bridgeEnv });
      return sharedBridge;
    },
  });
  const ctx = {
    settings: {
      localDriverBackend: 'rust-bridge',
      bridgeBinaryPath: bridgeBinary,
      operationMode: 'preferred',
      autoYield: false,
    },
  };

  t.after(async () => {
    await service.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  });

  // Warm up bridge and verify ready/1/1
  const warmState = await service.handlePanelRequest('state', {}, ctx);
  assert.equal(warmState.ok, true);
  assert.ok(sharedBridge);
  const st0 = await sharedBridge.status();
  assert.equal(st0.session.state, 'ready');
  const gen0 = st0.session.generation_id;

  // Enable slow /v1/targets discovery, then issue local cua_act with non-key-injecting clipboard mode
  slowMode = true;
  const staleActPromise = service.executeTool('cua_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'type', text: '', mode: 'clipboard', submit: false }],
    observeAfter: false,
  }, ctx);

  // Wait until cua_act is actually inside slow remote discovery
  await discoveryStarted;
  // Out-of-band stop on real bridge + immediate trusted panel handback WITHOUT calling panel state refresh
  await sharedBridge.stop({ reason: 'oob_stop_during_discovery' });
  const stStopped = await sharedBridge.status();
  assert.equal(stStopped.session.state, 'terminated');
  assert.ok(stStopped.session.generation_id > gen0);

  const handback = await service.handlePanelRequest('takeover', {
    targetId: 'local:primary',
    active: false,
  }, ctx, { fromHumanPanel: true });
  assert.equal(handback.ok, true);
  assert.equal((await sharedBridge.status()).session.state, 'ready');

  // Old batch must be rejected BEFORE reaching bridge typeText (never "unsupported: clipboard")
  const staleRes = await staleActPromise;
  assert.equal(staleRes.isError, true, staleRes.output);
  const staleOut = JSON.parse(staleRes.output);
  assert.equal(staleOut.ok, false);
  assert.equal(staleOut.code, 'batch_superseded_by_takeover');
  assert.equal(staleOut.executed, 0);
});

test('W12-03 real compiled dual cua-kiki-bridge + createCuaProviderServer: aborting caller wait keeps OS domain lock until handler exits (maxInFlight<=1)', async (t) => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'wu12-pivot-w1203-abort-lock-'));
  const busDir = path.join(workDir, 'bus');
  const lockDir = path.join(workDir, 'locks');
  await mkdir(busDir, { recursive: true });
  await mkdir(lockDir, { recursive: true });

  const sameDomainInFlight = { current: 0, max: 0, total: 0 };
  let otherDomainTotal = 0;
  let notifyAEntered;
  const aEntered = new Promise((resolve) => { notifyAEntered = resolve; });
  let releaseAHandler;
  const aCanExit = new Promise((resolve) => { releaseAHandler = resolve; });
  let notifyAExited;
  const aExited = new Promise((resolve) => { notifyAExited = resolve; });

  const provider = await createCuaProviderServer({
    providerId: 'r2-abort-lock-provider',
    busDir,
    handlers: {
      listTargets: async () => [
        {
          id: 'remote:service-pv',
          label: 'Remote Service PV',
          platform: 'linux',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1000, height: 1000, scaleFactor: 1, dpi: 96 },
          capabilities: ['screenshot', 'click', 'move', 'type', 'key', 'takeover'],
        },
        {
          id: 'remote:service-other',
          label: 'Remote Service Other Domain',
          platform: 'linux',
          online: true,
          takeoverActive: false,
          controlledBy: 'agent',
          dimensions: { width: 1000, height: 1000, scaleFactor: 1, dpi: 96 },
          capabilities: ['screenshot', 'click', 'move', 'type', 'key', 'takeover'],
        },
      ],
      observe: async () => { throw new Error('unused'); },
      act: async (body) => {
        if (body.targetId === 'remote:service-other') {
          otherDomainTotal += 1;
          return { ok: true, targetId: body.targetId, executed: body.actions.length, results: body.actions.map((a) => ({ kind: a.kind, ok: true })) };
        }
        sameDomainInFlight.current += 1;
        sameDomainInFlight.total += 1;
        sameDomainInFlight.max = Math.max(sameDomainInFlight.max, sameDomainInFlight.current);
        const firstClickX = body.actions?.[0]?.x;
        if (firstClickX === 700) {
          notifyAEntered();
          await aCanExit;
        }
        sameDomainInFlight.current -= 1;
        if (firstClickX === 700) {
          notifyAExited();
        }
        return { ok: true, targetId: body.targetId, executed: body.actions.length, results: body.actions.map((a) => ({ kind: a.kind, ok: true })) };
      },
      takeover: async () => ({ ok: true }),
    },
  });

  const envA = { ...process.env, KIKI_CUA_BUS_DIR: busDir, RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };
  const envB = { ...process.env, KIKI_CUA_BUS_DIR: busDir, RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };

  const serviceA = createCuaService({
    env: envA,
    dataDir: path.join(workDir, 'state-a'),
    rustBridgeFactory: ({ binaryPath }) => createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: envA }),
  });
  const serviceB = createCuaService({
    env: envB,
    dataDir: path.join(workDir, 'state-b'),
    rustBridgeFactory: ({ binaryPath }) => createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: envB }),
  });

  const ctx = {
    settings: {
      localDriverBackend: 'rust-bridge',
      bridgeBinaryPath: bridgeBinary,
      operationMode: 'preferred',
      autoYield: false,
    },
  };

  t.after(async () => {
    releaseAHandler();
    await serviceA.dispose();
    await serviceB.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  });

  await serviceA.handlePanelRequest('state', {}, ctx);
  await serviceB.handlePanelRequest('state', {}, ctx);

  // Process A starts long remote act on remote:service-pv
  const acA = new AbortController();
  const actAPromise = serviceA.executeTool('cua_act', {
    targetId: 'remote:service-pv',
    actions: [{ kind: 'click', x: 700, y: 500 }],
    observeAfter: false,
  }, { ...ctx, signal: acA.signal });

  await aEntered;
  assert.equal(sameDomainInFlight.current, 1);

  // Abort caller A locally while handler A is still running
  acA.abort(new Error('caller_cancelled_local_wait'));
  const actARes = await actAPromise;
  assert.equal(actARes.isError, true, actARes.output);
  const actAOut = JSON.parse(actARes.output);
  assert.equal(actAOut.ok, false);
  assert.equal(actAOut.code, 'remote_action_cancelled_pending');
  assert.equal(actAOut.remoteOutcomePending, true);
  assert.equal(actAOut.domainLockHeldUntilSettled, true);

  // Process B contends on the SAME domain while A's handler has NOT exited -> MUST be denied (zero overlap)
  const actBDuringA = await serviceB.executeTool('cua_act', {
    targetId: 'remote:service-pv',
    actions: [{ kind: 'click', x: 800, y: 500 }],
    observeAfter: false,
  }, ctx);
  assert.equal(actBDuringA.isError, true, actBDuringA.output);
  assert.equal(sameDomainInFlight.max, 1, 'Same-domain concurrent in-flight must never exceed 1 after local abort');
  assert.equal(sameDomainInFlight.total, 1, 'Contending process B must not reach handler while A is still in flight');

  // Distinct domain must remain unblocked while remote:service-pv is held
  const otherRes = await serviceB.executeTool('cua_act', {
    targetId: 'remote:service-other',
    actions: [{ kind: 'click', x: 100, y: 100 }],
    observeAfter: false,
  }, ctx);
  assert.ok(!otherRes.isError, otherRes.output);
  assert.equal(otherDomainTotal, 1);

  // Now let handler A exit and settle, then verify Process B can acquire and succeed cleanly
  releaseAHandler();
  await aExited;
  // Wait briefly for background settlement to release the OS file lock
  let bRecovered = null;
  for (let attempt = 0; attempt < 25; attempt += 1) {
    const attemptRes = await serviceB.executeTool('cua_act', {
      targetId: 'remote:service-pv',
      actions: [{ kind: 'click', x: 900, y: 500 }],
      observeAfter: false,
    }, ctx);
    if (!attemptRes.isError) {
      bRecovered = attemptRes;
      break;
    }
    await new Promise((resolve) => setTimeout(resolve, 40));
  }
  assert.ok(bRecovered, 'Process B should succeed on remote:service-pv once A truly settles and releases the domain lock');
  assert.equal(sameDomainInFlight.max, 1);
  assert.equal(sameDomainInFlight.total, 2);
});

test('W12-06 real compiled cua-kiki-bridge: persisted missing local:window:0x0 rejects implicit act zero-write, never ghosts online, and openPanelStream gates null-dimension windows', async (t) => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'wu12-pivot-w1206-restart-'));
  const stateDir = path.join(workDir, 'state');
  const actStateDir = path.join(workDir, 'state-implicit-act');
  const lockDir = path.join(workDir, 'locks');
  await mkdir(stateDir, { recursive: true });
  await mkdir(actStateDir, { recursive: true });
  await mkdir(lockDir, { recursive: true });
  await writeFile(path.join(stateDir, 'selected-target.json'), JSON.stringify({ selectedTargetId: 'local:window:0x0' }), 'utf8');
  await writeFile(path.join(actStateDir, 'selected-target.json'), JSON.stringify({ selectedTargetId: 'local:window:0x0' }), 'utf8');

  const bridgeEnv = { ...process.env, KIKI_CUA_BUS_DIR: path.join(workDir, 'empty-bus'), RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };
  const service = createCuaService({
    env: bridgeEnv,
    dataDir: stateDir,
    rustBridgeFactory: ({ binaryPath }) => createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: bridgeEnv }),
  });
  const implicitActService = createCuaService({
    env: bridgeEnv,
    dataDir: actStateDir,
    rustBridgeFactory: ({ binaryPath }) => createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: bridgeEnv }),
  });
  const ctx = {
    settings: {
      localDriverBackend: 'rust-bridge',
      bridgeBinaryPath: bridgeBinary,
      operationMode: 'preferred',
      autoYield: false,
    },
  };

  t.after(async () => {
    await implicitActService.dispose();
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  });

  // First implicit cua_act after restart with persisted dead window MUST reject with target_not_found (never fall back to local:primary)
  const implicitActRes = await implicitActService.executeTool('cua_act', {
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, ctx);
  assert.equal(implicitActRes.isError, true, implicitActRes.output);
  const implicitActOut = JSON.parse(implicitActRes.output);
  assert.equal(implicitActOut.ok, false);
  assert.equal(implicitActOut.code, 'target_not_found');
  assert.equal(implicitActOut.targetId, 'local:window:0x0');
  assert.equal(implicitActOut.executed, 0);

  // Two consecutive panel state calls must NEVER create an online ghost local:window:0x0
  const st1 = await service.handlePanelRequest('state', {}, ctx);
  assert.equal(st1.ok, true);
  assert.equal(st1.targets.some((item) => item.id === 'local:window:0x0'), false);
  assert.equal(st1.selectedTargetId, 'local:primary');

  const st2 = await service.handlePanelRequest('state', {}, ctx);
  assert.equal(st2.ok, true);
  assert.equal(st2.targets.some((item) => item.id === 'local:window:0x0'), false);
  assert.equal(st2.selectedTargetId, 'local:primary');

  // Pin a real rust-bridge window (which has null dimensions and no screenshot capability) and verify openPanelStream rejects cleanly without TypeError
  const winList = JSON.parse((await service.executeTool('cua_windows', { action: 'list' }, ctx)).output);
  if (winList.windows.length > 0) {
    const hwnd = winList.windows[0].hwnd;
    const winTargetId = `local:window:${hwnd}`;
    const fakeSession = {
      signal: new AbortController().signal,
      sendBinary: () => {},
      sendText: () => {},
      bufferedAmount: () => 0,
    };
    await assert.rejects(
      () => service.openPanelStream('screen', { targetId: winTargetId }, fakeSession, ctx),
      (err) => err && !(err instanceof TypeError) && (err.code === 'unsupported_capability' || err.code === 'stream_target_unavailable'),
    );
  }
});

test('W12-06 real compiled cua-kiki-bridge: selected window destruction or listWindows failure rejects implicit cua_act with zero driver writes', async (t) => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'wu12-pivot-w1206-implicit-'));
  const stateDir = path.join(workDir, 'state');
  const lockDir = path.join(workDir, 'locks');
  await mkdir(stateDir, { recursive: true });
  await mkdir(lockDir, { recursive: true });

  const bridgeEnv = { ...process.env, KIKI_CUA_BUS_DIR: path.join(workDir, 'empty-bus'), RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };
  const liveWindow = {
    hwnd: '0xBEEF',
    title: 'Ephemeral Target Window',
    bounds: { x: 100, y: 120, width: 640, height: 480 },
    dpi: 96,
    scaleFactor: 1,
  };
  let windowMode = 'present';
  let recordedWrites = 0;

  const service = createCuaService({
    env: bridgeEnv,
    dataDir: stateDir,
    rustBridgeFactory: ({ binaryPath }) => {
      const inner = createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: bridgeEnv });
      return {
        ...inner,
        listWindows: async (filter = '', opts = {}) => {
          if (windowMode === 'throw') {
            throw new Error('simulated_window_enum_failure');
          }
          const base = await inner.listWindows(filter, opts);
          const windows = Array.isArray(base?.windows) ? [...base.windows] : [];
          if (windowMode === 'present') {
            windows.unshift(liveWindow);
          }
          return { ...base, windows };
        },
        click: async (...args) => { recordedWrites += 1; return inner.click(...args); },
        move: async (...args) => { recordedWrites += 1; return inner.move(...args); },
        typeText: async (...args) => { recordedWrites += 1; return inner.typeText(...args); },
        pressKey: async (...args) => { recordedWrites += 1; return inner.pressKey(...args); },
        act: async (...args) => { recordedWrites += 1; return inner.act(...args); },
      };
    },
  });
  const ctx = {
    settings: {
      localDriverBackend: 'rust-bridge',
      bridgeBinaryPath: bridgeBinary,
      operationMode: 'preferred',
      autoYield: false,
    },
  };

  t.after(async () => {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  });

  // (a) Select live window, destroy it, then call cua_act omitting targetId without listing first
  const selectRes = await service.executeTool('cua_targets', {
    action: 'select',
    targetId: 'local:window:0xBEEF',
  }, ctx);
  assert.ok(!selectRes.isError, selectRes.output);

  windowMode = 'destroyed';
  const destroyedAct = await service.executeTool('cua_act', {
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, ctx);
  assert.equal(destroyedAct.isError, true, destroyedAct.output);
  const destroyedOut = JSON.parse(destroyedAct.output);
  assert.equal(destroyedOut.ok, false);
  assert.equal(destroyedOut.code, 'target_not_found');
  assert.equal(destroyedOut.targetId, 'local:window:0xBEEF');
  assert.equal(destroyedOut.executed, 0);
  assert.equal(recordedWrites, 0, 'Destroyed selected window must never fall back to writing local:primary');

  // (b) Re-select live window, make listWindows throw, verify implicit cua_act rejects without fallback write
  windowMode = 'present';
  const reselectRes = await service.executeTool('cua_targets', {
    action: 'select',
    targetId: 'local:window:0xBEEF',
  }, ctx);
  assert.ok(!reselectRes.isError, reselectRes.output);

  windowMode = 'throw';
  const enumFailAct = await service.executeTool('cua_act', {
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, ctx);
  assert.equal(enumFailAct.isError, true, enumFailAct.output);
  const enumFailOut = JSON.parse(enumFailAct.output);
  assert.equal(enumFailOut.ok, false);
  assert.equal(enumFailOut.code, 'window_enumeration_failed');
  assert.equal(enumFailOut.targetId, 'local:window:0xBEEF');
  assert.equal(enumFailOut.executed, 0);
  assert.equal(recordedWrites, 0, 'Window enumeration error must never fall back to writing local:primary');
});

test('W12-03 real dual compiled bridges: legal 4x9000ms long batch keeps cross-process OS domain lock held past 30s after local abort', async (t) => {
  assert.ok(existsSync(bridgeBinary), `Expected compiled bridge binary at ${bridgeBinary}`);
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'wu12-pivot-w1203-longbatch-'));
  const busDir = path.join(workDir, 'bus');
  const lockDir = path.join(workDir, 'locks');
  await mkdir(busDir, { recursive: true });
  await mkdir(lockDir, { recursive: true });

  const sameDomainInFlight = { current: 0, max: 0, total: 0 };
  let otherDomainTotal = 0;
  let notifyAEntered;
  const aEntered = new Promise((resolve) => { notifyAEntered = resolve; });
  let releaseAHandler;
  const aCanExit = new Promise((resolve) => { releaseAHandler = resolve; });
  let notifyAExited;
  const aExited = new Promise((resolve) => { notifyAExited = resolve; });

  const provider = await createCuaProviderServer({
    providerId: 'service-long-batch-pv',
    displayName: 'Dual Bridge Long Batch Provider',
    busDir,
    handlers: {
      listTargets: async () => ([
        {
          id: 'remote:service-long',
          label: 'Long Batch Remote Target',
          kind: 'remote-desktop',
          online: true,
          dimensions: { width: 1280, height: 800, scaleFactor: 1, dpi: 96 },
          capabilities: ['screenshot', 'click', 'wait'],
        },
        {
          id: 'remote:service-long-other',
          label: 'Other Long Batch Domain Target',
          kind: 'remote-desktop',
          online: true,
          dimensions: { width: 1280, height: 800, scaleFactor: 1, dpi: 96 },
          capabilities: ['screenshot', 'click'],
        },
      ]),
      observe: async () => { throw new Error('unused'); },
      act: async (body) => {
        if (body.targetId === 'remote:service-long-other') {
          otherDomainTotal += 1;
          return { ok: true, targetId: body.targetId, executed: body.actions.length, results: body.actions.map((a) => ({ kind: a.kind, ok: true })) };
        }
        sameDomainInFlight.current += 1;
        sameDomainInFlight.total += 1;
        sameDomainInFlight.max = Math.max(sameDomainInFlight.max, sameDomainInFlight.current);
        const isLongBatchA = Array.isArray(body.actions) && body.actions.length === 5 && body.actions[0]?.kind === 'wait';
        if (isLongBatchA) {
          notifyAEntered();
          await aCanExit;
        }
        sameDomainInFlight.current -= 1;
        if (isLongBatchA) {
          notifyAExited();
        }
        return { ok: true, targetId: body.targetId, executed: body.actions.length, results: body.actions.map((a) => ({ kind: a.kind, ok: true })) };
      },
      takeover: async () => ({ ok: true }),
    },
  });

  const envA = { ...process.env, KIKI_CUA_BUS_DIR: busDir, RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };
  const envB = { ...process.env, KIKI_CUA_BUS_DIR: busDir, RUSTCUA_LOCK_DIR: lockDir, RUSTCUA_KIKI_BRIDGE_BIN: bridgeBinary };

  const serviceA = createCuaService({
    env: envA,
    dataDir: path.join(workDir, 'state-a'),
    rustBridgeFactory: ({ binaryPath }) => createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: envA }),
  });
  const serviceB = createCuaService({
    env: envB,
    dataDir: path.join(workDir, 'state-b'),
    rustBridgeFactory: ({ binaryPath }) => createRustBridge({ binaryPath, embedded: true, idleTimeoutMs: 0, env: envB }),
  });

  const ctx = {
    settings: {
      localDriverBackend: 'rust-bridge',
      bridgeBinaryPath: bridgeBinary,
      operationMode: 'preferred',
      autoYield: false,
    },
  };

  t.after(async () => {
    releaseAHandler();
    await serviceA.dispose();
    await serviceB.dispose();
    await provider.close();
    await rm(workDir, { recursive: true, force: true });
  });

  await serviceA.handlePanelRequest('state', {}, ctx);
  await serviceB.handlePanelRequest('state', {}, ctx);

  // Legal public-contract batch: 4 x 9000ms wait + click (36s declared > old 30s fixed transport timeout)
  const acA = new AbortController();
  const actAPromise = serviceA.executeTool('cua_act', {
    targetId: 'remote:service-long',
    actions: [
      { kind: 'wait', durationMs: 9000 },
      { kind: 'wait', durationMs: 9000 },
      { kind: 'wait', durationMs: 9000 },
      { kind: 'wait', durationMs: 9000 },
      { kind: 'click', x: 700, y: 500 },
    ],
    observeAfter: false,
  }, { ...ctx, signal: acA.signal });

  await aEntered;
  assert.equal(sameDomainInFlight.current, 1);

  // Cancel caller A locally immediately while remote handler continues beyond 30s
  acA.abort(new Error('caller_cancelled_long_batch'));
  const actARes = await actAPromise;
  assert.equal(actARes.isError, true, actARes.output);
  const actAOut = JSON.parse(actARes.output);
  assert.equal(actAOut.ok, false);
  assert.equal(actAOut.code, 'remote_action_cancelled_pending');
  assert.equal(actAOut.remoteOutcomePending, true);
  assert.equal(actAOut.domainLockHeldUntilSettled, true);

  // Wait past the old 30s fixed transport timeout (31.5s) while handler A is still running
  await new Promise((resolve) => setTimeout(resolve, 31_500));

  // At 31.5s, Process B contends on the SAME domain -> MUST still be denied (no early 30s lock release!)
  const actBAt31s = await serviceB.executeTool('cua_act', {
    targetId: 'remote:service-long',
    actions: [{ kind: 'click', x: 800, y: 500 }],
    observeAfter: false,
  }, ctx);
  assert.equal(actBAt31s.isError, true, actBAt31s.output);
  assert.equal(sameDomainInFlight.max, 1, 'Same-domain concurrent in-flight must remain <= 1 past 30s for legal long batch');
  assert.equal(sameDomainInFlight.total, 1, 'Process B must not enter handler while A long batch is still in flight past 30s');

  // Distinct domain must remain unblocked at 31.5s
  const otherRes = await serviceB.executeTool('cua_act', {
    targetId: 'remote:service-long-other',
    actions: [{ kind: 'click', x: 100, y: 100 }],
    observeAfter: false,
  }, ctx);
  assert.ok(!otherRes.isError, otherRes.output);
  assert.equal(otherDomainTotal, 1);

  // Now let handler A truly finish and verify OS domain lock releases so Process B succeeds
  releaseAHandler();
  await aExited;
  let bRecovered = null;
  for (let attempt = 0; attempt < 30; attempt += 1) {
    const attemptRes = await serviceB.executeTool('cua_act', {
      targetId: 'remote:service-long',
      actions: [{ kind: 'click', x: 900, y: 500 }],
      observeAfter: false,
    }, ctx);
    if (!attemptRes.isError) {
      bRecovered = attemptRes;
      break;
    }
    await new Promise((resolve) => setTimeout(resolve, 40));
  }
  assert.ok(bRecovered, 'Process B should succeed on remote:service-long once A truly finishes and settles');
  assert.equal(sameDomainInFlight.max, 1);
  assert.equal(sameDomainInFlight.total, 2);
});

