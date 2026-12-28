import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import diagnosticsChannel from 'node:diagnostics_channel';
import { existsSync } from 'node:fs';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { deflateSync, inflateSync } from 'node:zlib';

import * as entryMod from '../entry.mjs';
import {
  DIVE_ACT_KINDS,
  DIVE_TARGET_ACTIONS,
  DIVE_WINDOW_ACTIONS,
  definitions,
  resolveOverrideHumanTakeoverPolicy,
} from '../lib/definitions.mjs';
import * as adapterMod from '../lib/device-runtime-adapter.mjs';
import {
  DeviceIpcError,
  assertNoSecretFields,
  canonicalizeTargetKey,
  createDeviceRuntimeAdapter,
  decodeActionReceipt,
  decodeControlTransition,
  decodeHandshakeAck,
  decodeLifecycleReceipt,
  decodeSnapshotL0,
  decodeWatchEvent,
  projectSnapshotToLegacyInventory,
  translateRustScreenFrame,
  unwrapDeviceIpcResponse,
} from '../lib/device-runtime-adapter.mjs';
import { createDiveService } from '../lib/dive-service.mjs';
import { createCuaProviderServer } from '../lib/provider-bus.mjs';
import { createDiveSlotHandlers, packBoundedE5Content } from '../lib/slots.mjs';
import {
  computeContextualCapabilities,
  computeControlBadgeState,
} from '../preview/control-badge.mjs';
import {
  RECT_COPYRECT,
  RECT_DEFLATE_RGBA,
  RECT_RAW_RGBA,
  RectFramebuffer,
  createFrameSink,
  extractAvcCodecFromAnnexB,
  inspectAnnexBNals,
  packRectV1Payload,
} from '../preview/frame-sink.mjs';
import {
  computeProportionalStageLayout,
  createInputRouter,
  nativePointToSurface,
  surfacePointToNative,
} from '../preview/input-router.mjs';
import { mountDivePreviewShell } from '../preview/preview-shell.mjs';
import { createScreenSession } from '../preview/screen-session.mjs';
import { computeRowActions, createTargetPicker } from '../preview/target-picker.mjs';
import * as transportMod from '../preview/transport.mjs';
import {
  FragmentReassembler,
  LEGACY_DIVE_MAGIC,
  LEGACY_STREAM_JPEG_KIND,
  LEGACY_STREAM_PNG_KIND,
  MEDIA_FLAGS,
  SCREEN_V2_HEADER_BYTES,
  bytesToHex,
  createInputEnvelope,
  decodeLegacyDiveFrame,
  decodeMediaFrameV2,
  encodeControlMessage,
  encodeMediaFrameV2,
  encodeMediaHeaderV2,
  fragmentMediaFrameV2,
  hexToBytes,
  isEpochCurrent,
} from '../preview/wire-v2.mjs';

const PLUGIN_ROOT = fileURLToPath(new URL('../', import.meta.url));
const LOCAL_RUST_FIXTURES_DIR = path.resolve(PLUGIN_ROOT, '../../crates/cua-devices/fixtures');
const RUST_FIXTURES_DIR = existsSync(LOCAL_RUST_FIXTURES_DIR)
  ? LOCAL_RUST_FIXTURES_DIR
  : path.resolve(PLUGIN_ROOT, '../../../wu-wave0-rust/crates/cua-devices/fixtures');

// Exact Wave 0 Rust compiled golden 32B Big-Endian header (screen_v2_header_32b.json)
const RUST_GOLDEN_HEADER_HEX = '4b44020300030020000000070000000300000400000000000000000000bc614e';

// Valid 1x1 PNG bytes for real frame capture / stream delivery
const PNG_1X1_BYTES = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO7+X8sAAAAASUVORK5CYII=',
  'base64',
);

async function startLoopbackProviderServer({ busDir, providerId, targets, onAct, onTakeover }) {
  const requests = [];
  const state = {
    targets: structuredClone(targets),
    takeoverByTarget: new Map(),
  };

  const srv = await createCuaProviderServer({
    providerId,
    busDir,
    heartbeatMs: 60_000,
    handlers: {
      async listTargets() {
        requests.push({ method: 'GET', url: '/v1/targets', body: null });
        return state.targets.map((t) => ({
          ...t,
          takeoverActive: Boolean(state.takeoverByTarget.get(t.id)?.takeoverActive ?? t.takeoverActive),
          controlledBy: state.takeoverByTarget.get(t.id)?.controlledBy || t.controlledBy || 'agent',
        }));
      },
      async observe(body) {
        requests.push({ method: 'POST', url: '/v1/observe', body });
        return {
          ok: true,
          targetId: body?.targetId || state.targets[0]?.id,
          mimeType: 'image/png',
          imageBase64: PNG_1X1_BYTES.toString('base64'),
          imageSize: { width: 1, height: 1 },
          logicalSize: { width: 1080, height: 2400 },
          dimensions: { width: 1080, height: 2400 },
          contentRect: { x: 0, y: 0, width: 1080, height: 2400 },
          screenshotId: `shot-${requests.length}`,
        };
      },
      async act(body, reqCtx) {
        requests.push({ method: 'POST', url: '/v1/act', body, fromHumanPanel: reqCtx.fromHumanPanel });
        if (onAct) {
          const custom = await onAct(body, state);
          if (custom) return custom.body;
        }
        if (body?.softTakeover && body?.targetId) {
          state.takeoverByTarget.set(body.targetId, {
            takeoverActive: true,
            controlledBy: 'human',
            kind: 'soft',
            epoch: 77,
          });
        }
        return {
          ok: true,
          targetId: body?.targetId,
          executed: Array.isArray(body?.actions) ? body.actions.length : 1,
          requestId: body?.requestId || body?.call_id || null,
          takeover: state.takeoverByTarget.get(body?.targetId) || { active: false },
        };
      },
      async takeover(body, reqCtx) {
        requests.push({ method: 'POST', url: '/v1/takeover', body, fromHumanPanel: reqCtx.fromHumanPanel });
        if (onTakeover) {
          const custom = await onTakeover(body, state);
          if (custom) return custom.body;
        }
        const active = Boolean(body?.takeoverActive ?? body?.active);
        const next = {
          takeoverActive: active,
          controlledBy: active ? 'human' : 'agent',
          acquiredBy: active ? (reqCtx.fromHumanPanel ? 'human' : 'agent') : null,
          kind: active ? (reqCtx.fromHumanPanel ? 'manual_lock' : 'agent_pause') : 'soft',
          epoch: active ? 5 : 6,
        };
        if (body?.targetId) state.takeoverByTarget.set(body.targetId, next);
        return { ok: true, targetId: body?.targetId, ...next };
      },
    },
  });

  return {
    requests,
    state,
    close: () => srv.close(),
  };
}

test('Anti-Slop & Bundle Purity: zero MockHarnessTransport/KapWS in production panel.html, zero duplicate adapter domain table, scripts --check pass', async () => {
  for (const script of ['scripts/sync-manifest.mjs', 'scripts/build-panel.mjs']) {
    const res = spawnSync(process.execPath, [path.join(PLUGIN_ROOT, script), '--check'], { encoding: 'utf8' });
    assert.equal(res.status, 0, `${script} --check failed: ${res.stderr}`);
  }

  // Real bundled panel.html must contain zero mock harness, zero KAP WebSocket dead code, and valid JS syntax
  const panelHtml = await readFile(path.join(PLUGIN_ROOT, 'panel.html'), 'utf8');
  assert.doesNotMatch(panelHtml, /MockHarnessTransport|createMockHarnessTransport/);
  assert.doesNotMatch(panelHtml, /createKapWebSocketTransport/);
  assert.doesNotMatch(panelHtml, /projectLegacyStateToSnapshot/);
  assert.equal(transportMod.MockHarnessTransport, undefined);
  assert.equal(transportMod.createKapWebSocketTransport, undefined);

  // Extract the actual bundled <script> from panel.html and verify it parses cleanly as strict JS
  const scriptMatch = panelHtml.match(/<script>([\s\S]*?)<\/script>/);
  assert.ok(scriptMatch, 'panel.html must contain bundled script');
  assert.doesNotThrow(() => new Function(scriptMatch[1]), 'panel.html bundled script must parse cleanly');

  // device-runtime-adapter must NOT export self-maintained static capability table or duplicate domain arbiter
  assert.equal(adapterMod.DEVICE_IPC_CAPABILITIES, undefined);
  assert.equal(adapterMod.canonicalDomainsForTarget, undefined);

  // Manifest 6-tool budget <= 15,600 B, 3 inline + 3 deferred, incremental fields present
  const manifest = JSON.parse(await readFile(path.join(PLUGIN_ROOT, 'kimi.plugin.json'), 'utf8'));
  const tools = manifest['x-kiki'].tools;
  assert.equal(tools.length, 6);
  assert.equal(tools.filter((t) => t.disclosure === 'inline').length, 3);
  const totalBytes = Buffer.byteLength(JSON.stringify(tools), 'utf8');
  assert.ok(totalBytes <= 15_600, `6-tool schema exceeded 15,600 B budget: ${totalBytes} B`);

  const targetsDef = definitions.find((t) => t.name === 'dive_targets');
  assert.deepEqual(targetsDef.parameters.properties.action.enum, DIVE_TARGET_ACTIONS);
  const actDef = definitions.find((t) => t.name === 'dive_act');
  assert.deepEqual(actDef.parameters.properties.actions.items.properties.kind.enum, DIVE_ACT_KINDS);
  assert.equal(actDef.parameters.properties.overrideHumanTakeover.default, undefined);
  const winDef = definitions.find((t) => t.name === 'dive_windows');
  assert.deepEqual(winDef.parameters.properties.action.enum, DIVE_WINDOW_ACTIONS);
});

test('W0B-01: thin device-runtime-adapter matches Rust ipc.rs/model.rs/stream.rs + golden fixtures, mounts in entry.mjs, and fails honestly when unmounted', async (t) => {
  t.after(async () => {
    entryMod.getDeviceRuntimeAdapter().configure({ transport: null, hostToken: null });
    await entryMod.deactivate().catch(() => {});
  });
  // Verify Rust golden fixtures directly when wu-wave0-rust worktree is present
  if (existsSync(RUST_FIXTURES_DIR)) {
    const screenHdr = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'screen_v2_header_32b.json'), 'utf8'));
    assert.equal(screenHdr.hex, RUST_GOLDEN_HEADER_HEX);

    const hsAck = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'handshake_ack.json'), 'utf8'));
    assert.equal(decodeHandshakeAck({ type: 'handshake_ack', payload: hsAck }).runtime_instance, hsAck.runtime_instance);

    const snapFixture = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'snapshot_l0.json'), 'utf8'));
    const decSnap = decodeSnapshotL0({ type: 'snapshot', payload: snapFixture });
    assert.equal(decSnap.records.length, snapFixture.records.length);
    assert.equal(projectSnapshotToLegacyInventory(decSnap).targets.length, snapFixture.records.length);

    const errVer = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'error_protocol_version_mismatch.json'), 'utf8'));
    assert.throws(() => unwrapDeviceIpcResponse({ type: 'error', payload: errVer }), (e) => e.code === 'protocol_version_mismatch');

    const ctrlFixtures = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'control_transitions.json'), 'utf8'));
    const ctrlList = Array.isArray(ctrlFixtures) ? ctrlFixtures : (ctrlFixtures.transitions || Object.values(ctrlFixtures));
    for (const item of ctrlList) {
      if (item && typeof item === 'object' && ('holder' in item || 'emergency_latched' in item || 'revoked_epoch' in item)) {
        decodeControlTransition({ type: 'control_transition', payload: item });
      }
    }

    const lifeFixtures = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'lifecycle_receipts.json'), 'utf8'));
    const lifeList = Array.isArray(lifeFixtures) ? lifeFixtures : (lifeFixtures.receipts || Object.values(lifeFixtures));
    for (const item of lifeList) {
      if (item && typeof item === 'object' && 'operation_id' in item) {
        decodeLifecycleReceipt({ type: 'lifecycle', payload: item });
      }
    }

    const actFixtures = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'action_receipts.json'), 'utf8'));
    const actList = Array.isArray(actFixtures) ? actFixtures : (actFixtures.receipts || Object.values(actFixtures));
    for (const item of actList) {
      if (item && typeof item === 'object' && 'call_id' in item) {
        decodeActionReceipt({ type: 'act_receipt', payload: item });
      }
    }

    const watchFixtures = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'watch_events.json'), 'utf8'));
    const watchList = Array.isArray(watchFixtures) ? watchFixtures : (watchFixtures.events || Object.values(watchFixtures));
    for (const item of watchList) {
      if (item && typeof item === 'object' && 'kind' in item) {
        decodeWatchEvent({ type: 'watch_event', payload: item });
      }
    }
  }

  // Verify wire envelope shapes match crates/cua-devices/src/ipc.rs exactly
  const handshakeFixture = existsSync(path.join(RUST_FIXTURES_DIR, 'handshake_ack.json'))
    ? JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'handshake_ack.json'), 'utf8'))
    : {
        protocol_version: 1,
        runtime_instance: '11111111-2222-4333-8444-555555555555',
        pid: 4242,
        capabilities: [
          'catalog.snapshot.l0',
          'catalog.watch.v1',
          'lifecycle.v1',
          'arbiter.physical_domains.v1',
          'control.takeover.v1',
          'control.emergency_stop.v1',
          'observe.passive_isolated.v1',
          'screen.dive_screen_v2',
          'local.desktop.v1',
          'local.desktop.input.v1',
        ],
      };
  const sentEnvelopes = [];
  const rustTransport = {
    async exchange(envelope) {
      sentEnvelopes.push(structuredClone(envelope));
      const { op } = envelope.request;
      if (op === 'handshake') {
        return {
          type: 'handshake_ack',
          payload: handshakeFixture,
        };
      }
      if (op === 'snapshot') {
        return {
          type: 'snapshot',
          payload: {
            runtime_instance: 'rust-live-1',
            rev: 4,
            freshness: 'fresh',
            selected: 'uu-device:5900566',
            emergency_latched: false,
            emergency_epoch: 0,
            records: [{
              key: 'uu-device:5900566',
              aliases: ['uu:5900566'],
              kind: 'remote_desktop',
              label: 'MacBook Air',
              presence: 'online',
              connection: { phase: 'ready', generation: 2, transport: 'uu-win32' },
              caps: { supported: ['observe', 'input', 'window_rescue'], usable: ['observe', 'input', 'window_rescue'] },
              geometry: { rev: 2, source_px: [2536, 1650], logical_px: [1268, 825], dpi: 2.0 },
              control: { holder: 'free', kind: 'soft', epoch: 0, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: false } },
            }],
          },
        };
      }
      if (op === 'lifecycle') {
        return {
          type: 'lifecycle',
          payload: {
            operation_id: 'op-42',
            target_key: envelope.request.request.target,
            op: envelope.request.request.op,
            status: 'pending',
          },
        };
      }
      if (op === 'window_action') {
        return {
          type: 'window_action_result',
          payload: { ok: true, action: envelope.request.action, window_id: envelope.request.window_id },
        };
      }
      if (op === 'emergency_stop') {
        return {
          type: 'control_transition',
          payload: { emergency_latched: true, emergency_epoch: 2, revoked_epoch: 2 },
        };
      }
      if (op === 'clear_emergency_stop') {
        return {
          type: 'control_transition',
          payload: { emergency_latched: false, emergency_epoch: 3, revoked_epoch: 3 },
        };
      }
      return { type: 'error', payload: { code: 'unsupported_op', message: op } };
    },
  };

  // WireScreenStreamFrame translation check (Rust serde tag `frame: "media"` + `wire_bytes`)
  const goldenWirePacket = new Uint8Array(32 + 6);
  goldenWirePacket.set(hexToBytes(RUST_GOLDEN_HEADER_HEX), 0);
  goldenWirePacket.set([0, 0, 0, 1, 0x65, 0x88], 32);
  const rustFrameEvent = translateRustScreenFrame({
    type: 'screen_frame',
    payload: {
      frame: 'media',
      payload: { wire_bytes: goldenWirePacket },
    },
  });
  assert.equal(rustFrameEvent.kind, 'binary');
  assert.equal(bytesToHex(rustFrameEvent.bytes.subarray(0, 32)), RUST_GOLDEN_HEADER_HEX);

  // Real entry.mjs mount check: before attaching transport, panel lifecycle & emergency_stop fail honestly
  const unmountedRes = await entryMod.handlePanelRequest('emergency_stop', { latched: true }, {});
  assert.equal(unmountedRes.ok, false);
  assert.match(unmountedRes.code, /device_runtime_not_mounted|unsupported_capability/);

  // Attach Rust transport through real entry.mjs activate() -> MUST auto-negotiate handshake without manual call!
  await entryMod.activate({ deviceRuntimeTransport: rustTransport, deviceHostToken: 'host-tok-1' });
  const tools = new Map();
  entryMod.register({ registerTool: (def, fn) => tools.set(def.name, fn) });

  const stateRes = await entryMod.handlePanelRequest('state', {}, {});
  assert.equal(stateRes.ok, true);
  assert.equal(stateRes.capabilities.lifecycle, true, 'activate() + real handshake_ack.json MUST negotiate lifecycle.v1');
  assert.equal(stateRes.capabilities.emergencyStop, true, 'activate() + hostToken + real handshake_ack.json MUST negotiate control.emergency_stop.v1');

  const listRes = JSON.parse((await tools.get('dive_targets')({ action: 'list' }, {})).output);
  assert.equal(listRes.driverBackend, 'cua-devices');
  assert.equal(listRes.targets[0].id, 'uu-device:5900566');

  const connRes = JSON.parse((await tools.get('dive_targets')({ action: 'connect', targetId: 'pve:campus:103' }, {})).output);
  assert.equal(connRes.receipt.status, 'pending');

  const rescueRes = JSON.parse((await tools.get('dive_windows')({ action: 'rescue', targetId: 'uu-device:5900566', hwnd: '0x9A120' }, {})).output);
  assert.equal(rescueRes.ok, true);

  // Verify exact Rust IPC envelope structures sent on the wire
  assert.equal(sentEnvelopes[0].protocol_version, 1);
  assert.equal(sentEnvelopes[0].request.op, 'handshake');
  assert.equal(sentEnvelopes[0].request.client_name, 'kiki-dive');
  assert.equal(sentEnvelopes[1].request.op, 'snapshot');
  assert.deepEqual(sentEnvelopes[1].request.scope, { scope: 'default' });
  const lifecycleEnv = sentEnvelopes.find((e) => e.request.op === 'lifecycle');
  assert.equal(lifecycleEnv.request.request.op, 'connect');
  assert.equal(lifecycleEnv.request.request.target, 'pve:campus:103');
  const winEnv = sentEnvelopes.find((e) => e.request.op === 'window_action');
  assert.equal(winEnv.request.action, 'rescue');
  assert.equal(winEnv.request.window_id, '0x9A120');

  // Panel emergency_stop latch attaches host_token & genuinely blocks subsequent dive_act even with overrideHumanTakeover: true!
  const estopRes = await entryMod.handlePanelRequest('emergency_stop', { latched: true, reason: 'double_escape' }, {});
  assert.equal(estopRes.ok, true);
  assert.equal(estopRes.emergencyLatched, true);
  const estopEnv = sentEnvelopes.find((e) => e.request.op === 'emergency_stop');
  assert.ok(estopEnv, 'emergency_stop IPC envelope must be sent');
  assert.equal(estopEnv.host_token, 'host-tok-1');

  const blockedAct = await tools.get('dive_act')({
    targetId: 'uu-device:5900566',
    overrideHumanTakeover: true,
    actions: [{ kind: 'click', x: 500, y: 500 }],
  }, {});
  const blockedParsed = JSON.parse(blockedAct.output);
  assert.equal(blockedParsed.ok, false);
  assert.equal(blockedParsed.code, 'emergency_stop_latched');

  // Unlatch emergency_stop and detach transport cleanly so entry singleton stays clean
  await entryMod.handlePanelRequest('emergency_stop', { latched: false }, {});
  entryMod.getDeviceRuntimeAdapter().configure({ transport: null, hostToken: null });
  await entryMod.deactivate();
});

test('W0B-02: wire-v2 32B golden parity, legacy 16B PNG/JPEG & v1/v2 epoch decoding, >32MiB reassembly, 64-bit leaseEpoch, and real openPanelStream bound cutover', async (t) => {
  // 1. Byte-exact 32B BE golden header + 64th/65th switch 32-bit epoch check
  const encoded = encodeMediaHeaderV2({
    kind: 'h264-annexb',
    flags: MEDIA_FLAGS.CONFIG | MEDIA_FLAGS.KEYFRAME,
    epoch: 7,
    geometryRev: 3,
    seq: 1024,
    baseSeq: 0,
    ptsUs: 12345678,
  });
  assert.equal(encoded.byteLength, SCREEN_V2_HEADER_BYTES);
  assert.equal(bytesToHex(encoded), RUST_GOLDEN_HEADER_HEX);

  const decoded = decodeMediaFrameV2(hexToBytes(RUST_GOLDEN_HEADER_HEX));
  assert.equal(decoded.ok, true);
  assert.equal(decoded.header.kind, 'h264-annexb');
  assert.equal(decoded.header.rustKind, 'h264_annex_b');
  assert.equal(decoded.header.epoch, 7);
  assert.equal(decoded.header.ptsUs, 12345678);
  assert.equal(isEpochCurrent(64, 0), false);
  assert.equal(isEpochCurrent(65, 1), false);
  assert.equal(isEpochCurrent(64, 64), true);

  // 2. Legacy 16B decoder matches dive-service.mjs (0x02=png, 0x03=jpeg; v1 f64 timestamp has hasEpoch:false)
  const legPng = new Uint8Array(20);
  const dv1 = new DataView(legPng.buffer);
  dv1.setUint8(0, LEGACY_DIVE_MAGIC);
  dv1.setUint8(1, LEGACY_STREAM_PNG_KIND);
  dv1.setUint16(2, 1920, false);
  dv1.setUint16(4, 1080, false);
  dv1.setUint16(6, 0, false);
  dv1.setFloat64(8, 1735200000000, false);
  const decLeg1 = decodeLegacyDiveFrame(legPng, { headerFormat: 'kiki-dive-png-stream-v1' });
  assert.equal(decLeg1.ok, true);
  assert.equal(decLeg1.header.kind, 'png');
  assert.equal(decLeg1.header.hasEpoch, false);
  assert.equal(decLeg1.header.epoch, null);

  const legJpegV2 = new Uint8Array(20);
  const dv2 = new DataView(legJpegV2.buffer);
  dv2.setUint8(0, LEGACY_DIVE_MAGIC);
  dv2.setUint8(1, LEGACY_STREAM_JPEG_KIND);
  dv2.setUint16(2, 1280, false);
  dv2.setUint16(4, 720, false);
  dv2.setUint16(6, 123, false);
  dv2.setUint32(8, 77, false);
  dv2.setUint32(12, 9999, false);
  const decLeg2 = decodeLegacyDiveFrame(legJpegV2, { headerFormat: 'kiki-dive-epoch-u32-v2' });
  assert.equal(decLeg2.ok, true);
  assert.equal(decLeg2.header.kind, 'jpeg');
  assert.equal(decLeg2.header.hasEpoch, true);
  assert.equal(decLeg2.header.epoch, 77);
  assert.equal(decLeg2.header.seq, 123);

  // 3. FragmentReassembler default maxFrameBytes=0 accepts > 32 MiB frame (e.g. 34 MiB 5K raw frame)
  const reassembler = new FragmentReassembler();
  reassembler.reset(10);
  const big34M = new Uint8Array(34 * 1024 * 1024);
  big34M[0] = 0xab;
  big34M[big34M.length - 1] = 0xcd;
  const frags34M = fragmentMediaFrameV2({
    kind: 'rgba-raw',
    flags: MEDIA_FLAGS.FULL_FRAME,
    epoch: 10,
    seq: 1,
  }, big34M, 17 * 1024 * 1024);
  assert.ok(frags34M.length >= 2);
  let fin = null;
  for (let i = 0; i < frags34M.length; i += 1) {
    fin = reassembler.push(decodeMediaFrameV2(frags34M[i]));
    if (i < frags34M.length - 1) assert.equal(fin.status, 'incomplete');
  }
  assert.equal(fin.status, 'complete');
  assert.equal(fin.payload.byteLength, 34 * 1024 * 1024);
  assert.equal(fin.payload[0], 0xab);
  assert.equal(fin.payload[fin.payload.length - 1], 0xcd);

  // 4. 64-bit leaseEpoch preserved in createInputEnvelope + targetId carried
  const envBig = createInputEnvelope({
    subscriptionId: 's1',
    targetId: 'phone:DEMO_PHONE_01',
    epoch: 12,
    geometryRev: 3,
    leaseEpoch: 9007199254740993n,
    seq: 1,
    kind: 'pointer_down',
  });
  assert.equal(envBig.leaseEpoch, 9007199254740993n);
  assert.equal(envBig.targetId, 'phone:DEMO_PHONE_01');

  // 5. Real dive-service.mjs openPanelStream -> bind target switch emits immediate `bound` + converges epoch
  const busDir = await mkdtemp(path.join(os.tmpdir(), 'dive-w0b02-'));
  const srvA = await startLoopbackProviderServer({
    busDir,
    providerId: 'prov-a',
    targets: [{ id: 'uu:1001', label: 'Host A', online: true, capabilities: ['screenshot', 'click'], dimensions: { width: 1920, height: 1080 } }],
  });
  const srvB = await startLoopbackProviderServer({
    busDir,
    providerId: 'prov-b',
    targets: [{ id: 'pve:campus:103', label: 'Host B', online: true, capabilities: ['screenshot', 'click'], dimensions: { width: 1024, height: 768 } }],
  });
  t.after(async () => {
    await srvA.close().catch(() => {});
    await srvB.close().catch(() => {});
    await rm(busDir, { recursive: true, force: true }).catch(() => {});
  });

  const svc = createDiveService({
    env: { ...process.env, KIKI_CUA_BUS_DIR: busDir },
    localDriver: {
      async listMonitors() { return { monitors: [] }; },
      async observe() {
        return {
          imageBuffer: PNG_1X1_BYTES,
          width: 1920,
          height: 1080,
          logicalWidth: 1920,
          logicalHeight: 1080,
        };
      },
      async dispose() {},
    },
  });
  t.after(async () => { await svc.dispose().catch(() => {}); });
  await svc.executeTool('dive_targets', { action: 'refresh' }, {});

  const emittedJson = [];
  const emittedBin = [];
  const abortCtrl = new AbortController();
  const fakeHostSession = {
    bufferedAmount: 0,
    signal: abortCtrl.signal,
    sendText(payload) {
      emittedJson.push(typeof payload === 'string' ? JSON.parse(payload) : payload);
    },
    sendBinary(payload) {
      emittedBin.push(payload);
    },
  };

  const handle = await svc.openPanelStream('screen', {
    targetId: 'uu:1001',
    headerFormat: 'epoch-u32-v2',
    epoch: 1,
    fps: 60,
    maxWidth: 5120,
    maxBufferedBytes: 0,
  }, fakeHostSession, {});
  t.after(() => {
    abortCtrl.abort();
    handle?.onClose?.();
  });

  assert.equal(handle.result.targetId, 'uu:1001');
  assert.equal(handle.result.headerFormat, 'epoch-u32-v2');
  assert.equal(handle.result.epoch, 1);

  const waitUntil = async (cond, timeoutMs = 2000) => {
    const deadline = Date.now() + timeoutMs;
    while (!cond() && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 20));
    }
    return cond();
  };

  assert.equal(await waitUntil(() => emittedBin.length >= 1), true, 'initial target must deliver at least one binary frame');

  // Switch target via selectTarget control message -> must immediately emit `bound` with bumped epoch and new target
  handle.onText(JSON.stringify({ type: 'selectTarget', targetId: 'pve:campus:103', epoch: 2 }));
  assert.equal(await waitUntil(() => emittedJson.some((m) => m?.type === 'bound' && m.targetId === 'pve:campus:103')), true, 'selectTarget must emit immediate bound event');
  const switchedBound = emittedJson.filter((m) => m?.type === 'bound').at(-1);
  assert.equal(switchedBound.targetId, 'pve:campus:103');
  assert.equal(switchedBound.epoch, 2);

  // requestKeyframe triggers an immediate capture without waiting for slow heartbeat
  const binBeforeKf = emittedBin.length;
  handle.onText(JSON.stringify({ type: 'requestKeyframe' }));
  assert.equal(await waitUntil(() => emittedBin.length > binBeforeKf), true, 'requestKeyframe must nudge immediate frame capture');

  handle.onClose?.();
  await svc.dispose();
  await srvA.close();
  await srvB.close();
  await rm(busDir, { recursive: true, force: true });
});

test('W0B-03 & W0B-04: strict panel action parsing (no click(0,0)), explicit target routing, release never steals takeover, atomic Android soft-preempt, and requestId idempotency', async (t) => {
  const busDir = await mkdtemp(path.join(os.tmpdir(), 'dive-w0b03-'));
  let localClickCalls = 0;

  const srvA = await startLoopbackProviderServer({
    busDir,
    providerId: 'prov-a',
    targets: [{ id: 'uu:1001', label: 'Target A', online: true, dimensions: { width: 1920, height: 1080 } }],
  });
  const srvB = await startLoopbackProviderServer({
    busDir,
    providerId: 'prov-b',
    targets: [{ id: 'pve:campus:103', label: 'Target B', online: true, dimensions: { width: 1024, height: 768 } }],
  });
  const srvPhone = await startLoopbackProviderServer({
    busDir,
    providerId: 'prov-phone',
    targets: [{
      id: 'phone:DEMO_PHONE_01',
      label: 'Xiaomi 12S Ultra',
      kind: 'android_phone',
      online: true,
      dimensions: { width: 1080, height: 2400 },
      takeover: { active: false, source: 'agent', kind: 'soft' },
    }],
  });
  t.after(async () => {
    await srvA.close().catch(() => {});
    await srvB.close().catch(() => {});
    await srvPhone.close().catch(() => {});
    await rm(busDir, { recursive: true, force: true }).catch(() => {});
  });

  const svc = createDiveService({
    env: { ...process.env, KIKI_CUA_BUS_DIR: busDir },
    localDriver: {
      async listMonitors() {
        return { monitors: [{ id: 'local:primary', primary: true, bounds: { x: 0, y: 0, width: 1920, height: 1080 }, scaleFactor: 1 }] };
      },
      async act() { localClickCalls += 1; return { ok: true, executed: 1 }; },
      async dispose() {},
    },
  });
  t.after(async () => { await svc.dispose().catch(() => {}); });

  await svc.executeTool('dive_targets', { action: 'refresh' }, {});
  await svc.executeTool('dive_targets', { action: 'select', targetId: 'uu:1001' }, {});

  // 1. Malformed / unknown panel action MUST return invalid_action and make 0 calls (NEVER defaults to click(0,0))
  const badRes = await svc.handlePanelRequest('action', { bogusField: true }, {}, { fromHumanPanel: true });
  assert.equal(badRes.ok, false);
  assert.equal(badRes.code, 'invalid_action');
  assert.equal(localClickCalls, 0);
  assert.equal(srvA.requests.filter((r) => r.url === '/v1/act').length, 0);

  // 2. Explicit inputEnvelope.targetId = B while selectedTargetId = A MUST route to B, leaving A untouched
  const routedRes = await svc.handlePanelRequest('action', {
    inputEnvelope: {
      type: 'input',
      targetId: 'pve:campus:103',
      kind: 'pointer_down',
      x: 500,
      y: 400,
      button: 'left',
      epoch: 2,
    },
  }, {}, { fromHumanPanel: true });
  assert.equal(routedRes.ok, true, `routedRes failed: ${JSON.stringify(routedRes)}`);
  assert.equal(srvB.requests.filter((r) => r.url === '/v1/act').length, 1);
  assert.equal(srvA.requests.filter((r) => r.url === '/v1/act').length, 0);

  // 3. pointer_cancel / key_up release event MUST NOT acquire human takeover lock on idle target
  const cancelRes = await svc.handlePanelRequest('action', {
    inputEnvelope: {
      type: 'input',
      targetId: 'uu:1001',
      kind: 'pointer_cancel',
      epoch: 2,
    },
  }, {}, { fromHumanPanel: true });
  assert.equal(cancelRes.ok, true);
  assert.equal(srvA.requests.filter((r) => r.url === '/v1/takeover').length, 0);

  // 4. Android atomic softPreempt first pointer_down sends ONE /v1/act with softTakeover:true, takeoverKind:'soft'
  const softRes = await svc.handlePanelRequest('action', {
    inputEnvelope: {
      type: 'input',
      targetId: 'phone:DEMO_PHONE_01',
      kind: 'pointer_down',
      x: 540,
      y: 1200,
      button: 'left',
      softPreempt: true,
      epoch: 3,
    },
  }, {}, { fromHumanPanel: true });
  assert.equal(softRes.ok, true);
  const phoneActs = srvPhone.requests.filter((r) => r.url === '/v1/act');
  assert.equal(phoneActs.length, 1, 'Android soft-preempt must be delivered atomically in a single /v1/act call');
  assert.equal(phoneActs[0].body.softTakeover, true);
  assert.equal(phoneActs[0].body.takeoverKind, 'soft');
  assert.equal(srvPhone.requests.filter((r) => r.url === '/v1/takeover').length, 0);

  // 5. W0B-04: requestId idempotency deduplication on dive_act
  const parseToolOut = (res) => {
    const raw = Array.isArray(res?.output)
      ? (res.output.find((p) => p?.type === 'text')?.text || '{}')
      : String(res?.output || '{}');
    return JSON.parse(raw);
  };
  const actCallsBefore = srvA.requests.filter((r) => r.url === '/v1/act').length;
  const firstAct = parseToolOut(await svc.executeTool('dive_act', {
    targetId: 'uu:1001',
    requestId: 'req-dedup-1',
    actions: [{ kind: 'click', x: 200, y: 300 }],
  }, { sessionId: 'owner-1' }));
  assert.equal(firstAct.ok, true);

  const dupAct = parseToolOut(await svc.executeTool('dive_act', {
    targetId: 'uu:1001',
    requestId: 'req-dedup-1',
    actions: [{ kind: 'click', x: 200, y: 300 }],
  }, { sessionId: 'owner-1' }));
  assert.equal(dupAct.ok, true);
  assert.equal(dupAct.deduplicated, true);

  const actCallsAfterDup = srvA.requests.filter((r) => r.url === '/v1/act').length;
  assert.equal(actCallsAfterDup - actCallsBefore, 1, 'Duplicate requestId must hit loopback /v1/act strictly ONCE');
  const forwardedAct = srvA.requests.filter((r) => r.url === '/v1/act').at(-1);
  assert.equal(forwardedAct.body.requestId, 'req-dedup-1');
  assert.equal(forwardedAct.body.call_id, 'req-dedup-1');

  // Same requestId with DIFFERENT payload MUST return call_id_payload_mismatch and NOT execute!
  const mismatchAct = parseToolOut(await svc.executeTool('dive_act', {
    targetId: 'uu:1001',
    requestId: 'req-dedup-1',
    actions: [{ kind: 'click', x: 999, y: 999 }],
  }, { sessionId: 'owner-1' }));
  assert.equal(mismatchAct.ok, false);
  assert.equal(mismatchAct.code, 'call_id_payload_mismatch');
  assert.equal(srvA.requests.filter((r) => r.url === '/v1/act').length - actCallsBefore, 1);

  // Idempotency on dive_targets mutating call (select)
  const t1 = parseToolOut(await svc.executeTool('dive_targets', {
    action: 'select',
    targetId: 'pve:campus:103',
    requestId: 'req-target-1',
  }, { sessionId: 'owner-1' }));
  assert.equal(t1.ok, true);
  const t2 = parseToolOut(await svc.executeTool('dive_targets', {
    action: 'select',
    targetId: 'pve:campus:103',
    requestId: 'req-target-1',
  }, { sessionId: 'owner-1' }));
  assert.equal(t2.deduplicated, true);
  const tMismatch = parseToolOut(await svc.executeTool('dive_targets', {
    action: 'select',
    targetId: 'uu:1001',
    requestId: 'req-target-1',
  }, { sessionId: 'owner-1' }));
  assert.equal(tMismatch.ok, false);
  assert.equal(tMismatch.code, 'call_id_payload_mismatch');

  await svc.dispose();
  await srvA.close();
  await srvB.close();
  await srvPhone.close();
  await rm(busDir, { recursive: true, force: true });
});

test('W0B-05: real child_process zero-spawn on cold E5/E12/list (with symmetric positive refresh), packBoundedE5Content exact UTF-8 & XML safety across 1..2048 bytes, and offline E12 fidelity', async (t) => {
  const busDir = await mkdtemp(path.join(os.tmpdir(), 'dive-w0b05-'));
  const srv = await startLoopbackProviderServer({
    busDir,
    providerId: 'prov-cold',
    targets: [{ id: 'phone:DEMO_PHONE_01', label: 'Xiaomi 12S Ultra', kind: 'android_phone', online: true, dimensions: { width: 1080, height: 2400 } }],
  });
  t.after(async () => {
    await srv.close().catch(() => {});
    await rm(busDir, { recursive: true, force: true }).catch(() => {});
  });

  let spawnCount = 0;
  const onSpawn = () => { spawnCount += 1; };
  const cpChan = diagnosticsChannel.channel('child_process');
  cpChan.subscribe(onSpawn);

  try {
    const svc = createDiveService({
      env: { ...process.env, KIKI_CUA_BUS_DIR: busDir },
      operatorBinaryPath: 'rust-cua-nonexistent-cold-test.exe',
    });
    t.after(async () => { await svc.dispose().catch(() => {}); });
    const slots = createDiveSlotHandlers(svc);

    // 1. Cold E5, cold E12, and L0 dive_targets(list) MUST trigger 0 spawns and 0 remote HTTP probes
    const coldE5 = await slots['E5:prompt-context']({ toolContext: 'cold' }, {});
    assert.deepEqual(coldE5, { sections: [] });

    const coldE12 = await slots['E12:server-gui-slots']({ kind: 'describe' }, {});
    const capsule = coldE12.guiSlots.find((s) => s.id === 'dive-target-capsule');
    assert.equal(capsule.dotTone, 'neutral');
    assert.match(capsule.valueText, /Unverified|Idle/i);

    const l0List = JSON.parse((await svc.executeTool('dive_targets', { action: 'list' }, {})).output);
    assert.equal(l0List.freshness, 'cold');
    assert.equal(spawnCount, 0, 'Cold E5/E12/list MUST spawn 0 child processes');
    assert.equal(srv.requests.length, 0, 'L0 list MUST make 0 HTTP calls to remote providers');

    // Symmetric positive control on the SAME observation point: explicit `refresh` probes remote provider!
    const refreshed = JSON.parse((await svc.executeTool('dive_targets', { action: 'refresh' }, {})).output);
    assert.ok(srv.requests.filter((r) => r.url === '/v1/targets').length >= 1, 'Explicit refresh MUST probe remote provider');
    assert.ok(refreshed.targets.some((t) => t.id === 'phone:DEMO_PHONE_01'));

    // Select phone, then stop its provider so phone goes offline/missing -> E12 MUST keep phone icon & Offline (never swap to local:primary or say Ready)
    await svc.executeTool('dive_targets', { action: 'select', targetId: 'phone:DEMO_PHONE_01' }, {});
    await srv.close();
    await svc.executeTool('dive_targets', { action: 'refresh' }, {});
    const offlineE12 = await slots['E12:server-gui-slots']({ kind: 'describe' }, {});
    const offlineCapsule = offlineE12.guiSlots.find((s) => s.id === 'dive-target-capsule');
    assert.match(offlineCapsule.label.default, /phone:DEMO_PHONE_01/i);
    assert.equal(offlineCapsule.icon, 'smartphone');
    assert.doesNotMatch(offlineCapsule.valueText, /^Ready$/i);
    assert.match(offlineCapsule.valueText, /Offline|Unverified/i);

    await svc.dispose();
  } finally {
    cpChan.unsubscribe(onSpawn);
    await rm(busDir, { recursive: true, force: true });
  }

  // 2. packBoundedE5Content: exhaustively verify budgets 1..2048 UTF-8 bytes & valid XML <operator-sessions>
  const manyRemotes = Array.from({ length: 24 }, (_, i) => ({
    id: `v42:node-${i}:desktop`,
    label: `上海研发机_${i}_高分屏`,
    dimensions: { width: 5120, height: 2880 },
  }));
  const realSessions = [
    { session_id: 'op-1', state: 'running', target: 'uu-device:5900566', summary: '登录审批与表单核验中' },
    { session_id: 'op-2', state: 'awaiting_input', target: 'phone:DEMO_PHONE_01', summary: '等待用户确认短信验证码' },
  ];
  let sawValidXmlSessions = false;
  for (let budget = 1; budget <= 2048; budget += 1) {
    const out = packBoundedE5Content({
      selectedTargetId: 'uu-device:5900566',
      takeoverActive: true,
      remoteTargets: manyRemotes,
      sessions: realSessions,
      maxBytes: budget,
    });
    const bytes = Buffer.byteLength(out, 'utf8');
    assert.ok(bytes <= budget, `packBoundedE5Content exceeded budget=${budget}: got ${bytes} bytes`);
    const hasOpen = out.includes('<operator-sessions>');
    const hasClose = out.includes('</operator-sessions>');
    assert.equal(hasOpen, hasClose, `Broken XML tag at budget=${budget}: ${out}`);
    if (hasOpen && hasClose) sawValidXmlSessions = true;
  }
  assert.equal(sawValidXmlSessions, true, 'packBoundedE5Content MUST emit real <operator-sessions> when budget allows');

  // 3. E5 null selectedTargetId MUST NEVER emit literal "Selected target: null."
  const nullContent = packBoundedE5Content({ selectedTargetId: null, emergencyLatched: true });
  assert.doesNotMatch(nullContent, /Selected target:\s*null/i);
  assert.match(nullContent, /Selected target:\s*unverified/i);
  const emptySvc = {
    peekTargets: async () => ({ selectedTargetId: null, targets: [], emergencyLatched: false }),
    peekOperatorContext: async () => ({ sessions: [] }),
  };
  const emptySlots = createDiveSlotHandlers(emptySvc);
  const activeEmptyE5 = await emptySlots['E5:prompt-context']({ toolContext: 'active' }, {});
  assert.deepEqual(activeEmptyE5, { sections: [] }, 'Active E5 with unverified null target and no alerts/remotes must stay empty rather than emitting Selected target: null.');
});

test('W0B-06 & W0B-07: real Annex-B NAL [7,8]/[7,8,6,5]/[1] FSM, cooldown reset on switch, async bitmap/Deflate generation guard, RectV1 chainBroken, and ScreenSession lost/presented/target-scoped takeover', async (t) => {
  const inflate = async (bytes) => new Uint8Array(inflateSync(bytes));

  // 1. Annex-B NAL inspection & WebCodecs FSM
  const spsPpsOnly = new Uint8Array([0, 0, 0, 1, 0x67, 0x64, 0x00, 0x20, 0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80]);
  const spsPpsSeiIdr = new Uint8Array([
    0, 0, 0, 1, 0x67, 0x64, 0x00, 0x20,
    0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80,
    0, 0, 0, 1, 0x06, 0x05, 0x01, 0x00,
    0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
  ]);
  const pSlice = new Uint8Array([0, 0, 0, 1, 0x41, 0x9a, 0x22]);

  const infoConfig = inspectAnnexBNals(spsPpsOnly);
  assert.deepEqual(infoConfig.nalTypes, [7, 8]);
  assert.equal(infoConfig.hasSps, true);
  assert.equal(infoConfig.hasPps, true);
  assert.equal(infoConfig.hasIdr, false);
  assert.equal(extractAvcCodecFromAnnexB(spsPpsOnly), 'avc1.640020');

  const infoIdr = inspectAnnexBNals(spsPpsSeiIdr);
  assert.deepEqual(infoIdr.nalTypes, [7, 8, 6, 5]);
  assert.equal(infoIdr.hasIdr, true);

  let decodedChunks = [];
  let keyframeReqs = [];
  class MockVideoDecoder {
    constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; }
    static async isConfigSupported() { return { supported: true }; }
    configure() { this.state = 'configured'; }
    decode(chunk) {
      decodedChunks.push(chunk);
      this.init.output({ displayWidth: 1080, displayHeight: 2400, close() {} });
    }
    close() { this.state = 'closed'; }
  }
  class MockEncodedVideoChunk { constructor(init) { Object.assign(this, init); } }

  let nowMs = 1000;
  const sink = createFrameSink({
    inflate,
    VideoDecoderCtor: MockVideoDecoder,
    EncodedVideoChunkCtor: MockEncodedVideoChunk,
    now: () => nowMs,
    onRequestKeyframe: (r) => keyframeReqs.push(r),
  });
  sink.resetForTargetSwitch(10);

  // Pure SPS+PPS [7,8] configures codec but MUST NOT clear waitingForKeyframe or decode!
  const cfgRes = await sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb',
    flags: MEDIA_FLAGS.CONFIG,
    epoch: 10,
    seq: 1,
    ptsUs: 100,
  }, spsPpsOnly)));
  assert.equal(cfgRes.presented, false);
  assert.equal(decodedChunks.length, 0);

  // P-frame [1] after pure config (no IDR yet) MUST be rejected and request keyframe
  const orphanAfterConfig = await sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb',
    flags: 0,
    epoch: 10,
    seq: 2,
    baseSeq: 1,
    ptsUs: 200,
  }, pSlice)));
  assert.equal(orphanAfterConfig.ok, false);
  assert.equal(decodedChunks.length, 0);
  assert.equal(keyframeReqs.length, 1);

  // Real SPS+PPS+SEI+IDR [7,8,6,5] decodes AND allows consecutive P-frames [1] to play continuously
  const idrRes = await sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb',
    flags: MEDIA_FLAGS.CONFIG | MEDIA_FLAGS.KEYFRAME,
    epoch: 10,
    seq: 3,
    baseSeq: 0,
    ptsUs: 300,
  }, spsPpsSeiIdr)));
  assert.equal(idrRes.ok, true);
  assert.equal(decodedChunks.length, 1);
  assert.equal(decodedChunks[0].type, 'key');

  const pOk1 = await sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb',
    flags: 0,
    epoch: 10,
    seq: 4,
    baseSeq: 3,
    ptsUs: 400,
  }, pSlice)));
  assert.equal(pOk1.ok, true);
  assert.equal(decodedChunks.length, 2);
  assert.equal(decodedChunks[1].type, 'delta');

  // Gap in P-frame baseSeq (expects 4, receives baseSeq=2) -> must drop & request new IDR
  nowMs += 500;
  const pGap = await sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb',
    flags: 0,
    epoch: 10,
    seq: 6,
    baseSeq: 2,
    ptsUs: 600,
  }, pSlice)));
  assert.equal(pGap.ok, false);
  assert.equal(decodedChunks.length, 2);
  assert.equal(keyframeReqs.length, 2);

  // Target switch MUST reset 350ms keyframe cooldown (even at same nowMs without advancing clock!)
  sink.resetForTargetSwitch(11);
  const immediateOrphan = await sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb',
    flags: 0,
    epoch: 11,
    seq: 1,
    ptsUs: 700,
  }, pSlice)));
  assert.equal(immediateOrphan.ok, false);
  assert.equal(keyframeReqs.length, 3, 'New target keyframe request must not be throttled by old target cooldown');
  assert.equal(keyframeReqs[2].epoch, 11);

  // 2. Async createImageBitmap post-await guard: slow frame A resolving after target switch B is discarded
  let resolveBitmapA;
  const bitmapA = { width: 100, height: 100, closed: false, close() { this.closed = true; } };
  let drawnBitmaps = 0;
  const fakeCanvas = {
    width: 100,
    height: 100,
    getContext: () => ({
      fillStyle: '',
      save() {}, restore() {}, translate() {}, rotate() {}, clearRect() {}, fillRect() {},
      drawImage() { drawnBitmaps += 1; },
      putImageData() {},
      createImageData: (w, h) => ({ data: new Uint8ClampedArray(w * h * 4), width: w, height: h }),
    }),
  };
  const asyncSink = createFrameSink({
    canvas: fakeCanvas,
    createImageBitmapFn: () => new Promise((r) => { resolveBitmapA = () => r(bitmapA); }),
  });
  asyncSink.resetForTargetSwitch(20);
  const pushPromise = asyncSink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'png',
    flags: MEDIA_FLAGS.FULL_FRAME,
    epoch: 20,
    seq: 1,
  }, PNG_1X1_BYTES)));
  // Switch target BEFORE bitmap A finishes decoding!
  asyncSink.resetForTargetSwitch(21);
  resolveBitmapA();
  const asyncRes = await pushPromise;
  assert.equal(asyncRes.presented, false);
  assert.equal(drawnBitmaps, 0, 'Stale async bitmap from target A must NEVER draw onto target B');
  assert.equal(bitmapA.closed, true, 'Discarded stale ImageBitmap must be closed');

  // 3. RectFramebuffer chainBroken & async Deflate resetGen guard
  let resolveInflate;
  const slowFb = new RectFramebuffer({
    inflate: () => new Promise((r) => { resolveInflate = () => r(new Uint8Array(4)); }),
  });
  slowFb.reset(30);
  const fullPkt = decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'rect-v1',
    flags: MEDIA_FLAGS.FULL_FRAME | MEDIA_FLAGS.KEYFRAME,
    epoch: 30,
    seq: 1,
  }, packRectV1Payload({
    fbWidth: 1,
    fbHeight: 1,
    rects: [{ encoding: RECT_DEFLATE_RGBA, x: 0, y: 0, width: 1, height: 1, data: new Uint8Array([1, 2]) }],
  })));
  const slowPromise = slowFb.applyFrame(fullPkt);
  slowFb.reset(31);
  resolveInflate();
  const slowRes = await slowPromise;
  assert.equal(slowRes.ok, false);
  assert.equal(slowRes.reason, 'stale_after_inflate');

  // RectFramebuffer chainBroken: once a delta fails with gap, even a later delta referencing old lastSeq is rejected until full keyframe
  const fb = new RectFramebuffer({ inflate });
  fb.reset(40);
  const red1x1 = new Uint8Array([255, 0, 0, 255]);
  assert.equal((await fb.applyFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'rect-v1',
    flags: MEDIA_FLAGS.FULL_FRAME | MEDIA_FLAGS.KEYFRAME,
    epoch: 40,
    seq: 5,
  }, packRectV1Payload({
    fbWidth: 2,
    fbHeight: 2,
    rects: [{ encoding: RECT_RAW_RGBA, x: 0, y: 0, width: 1, height: 1, data: red1x1 }],
  }))))).ok, true);
  // Gap delta breaks chain
  const broken = await fb.applyFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'rect-v1',
    flags: 0,
    epoch: 40,
    seq: 7,
    baseSeq: 6,
  }, packRectV1Payload({ fbWidth: 2, fbHeight: 2, rects: [] }))));
  assert.equal(broken.ok, false);
  // Another delta trying to attach to old seq 5 MUST STILL FAIL because chain is broken!
  const afterBroken = await fb.applyFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'rect-v1',
    flags: 0,
    epoch: 40,
    seq: 8,
    baseSeq: 5,
  }, packRectV1Payload({
    fbWidth: 2,
    fbHeight: 2,
    rects: [{ encoding: RECT_COPYRECT, x: 1, y: 1, width: 1, height: 1, srcX: 0, srcY: 0 }],
  }))));
  assert.equal(afterBroken.ok, false);
  assert.equal(afterBroken.needsFullFrame, true);

  // 4. W0B-07: ScreenSession requires presented===true (no fake streaming without decoder), filters takeover by targetKey, and supports paused switchTarget
  let streamCbs = null;
  const sentCtrl = [];
  const mockTransport = {
    async openScreenStream(offer, cbs) {
      streamCbs = cbs;
      return {
        supportsInPlaceBind: true,
        initialReady: {
          subscriptionId: 'sub-1',
          targetKey: offer.targetId,
          epoch: 1,
          actualCodec: 'png',
          geometry: { rev: 1, source_px: [1024, 768] },
          control: { holder: 'free', kind: 'soft', epoch: 0 },
        },
        sendControl: (m) => sentCtrl.push(m),
        close() {},
      };
    },
  };

  // Sink WITHOUT createImageBitmap MUST NOT present PNG and MUST NOT flip session to streaming!
  const noDecodeSink = createFrameSink({ createImageBitmapFn: null });
  const router = createInputRouter();
  const takeoverEvents = [];
  const sessionNoDecode = createScreenSession({
    transport: mockTransport,
    frameSink: noDecodeSink,
    inputRouter: router,
    onTakeoverEvent: (ev) => takeoverEvents.push(ev),
  });
  t.after(() => sessionNoDecode.close());
  await sessionNoDecode.open('pve:campus:103');
  streamCbs.onBinary(encodeMediaFrameV2({ kind: 'png', flags: MEDIA_FLAGS.FULL_FRAME, epoch: 1, seq: 1 }, PNG_1X1_BYTES));
  await new Promise((r) => setTimeout(r, 15));
  assert.notEqual(sessionNoDecode.getState().phase, 'streaming', 'Undecoded frame must NOT claim streaming phase');

  // Target-scoped takeover filter: takeover event for target B must NOT unlock/mutate target A's router control
  const testLayout = { offsetX: 0, offsetY: 0, width: 1024, height: 768, rotation: 0 };
  const testGeom = { sourceWidth: 1024, sourceHeight: 768, contentRect: { x: 0, y: 0, width: 1024, height: 768 }, rotation: 0 };
  router.setSessionPhase('streaming');
  streamCbs.onControl(encodeControlMessage({
    type: 'takeover',
    targetKey: 'uu-device:5900566',
    holder: 'human',
    kind: 'manual_lock',
    epoch: 9,
  }));
  const stillBlocked = router.handlePointerDown({ pointerId: 1, uiX: 100, uiY: 100, layout: testLayout, geometry: testGeom });
  assert.equal(stillBlocked.accepted, false, 'Cross-target takeover event must NOT unlock target A router');
  assert.equal(stillBlocked.reason, 'takeover_required');
  // Symmetric positive: takeover event for bound target A DOES unlock target A router
  streamCbs.onControl(encodeControlMessage({
    type: 'takeover',
    targetKey: 'pve:campus:103',
    holder: 'human',
    kind: 'manual_lock',
    epoch: 10,
  }));
  const nowAllowed = router.handlePointerDown({ pointerId: 2, uiX: 100, uiY: 100, layout: testLayout, geometry: testGeom });
  assert.equal(nowAllowed.accepted, true, 'Same-target takeover event MUST unlock target A router');

  // Paused target switch still updates bound target cleanly
  sessionNoDecode.setPaused(true);
  await sessionNoDecode.switchTarget('uu-device:5900566');
  assert.equal(sessionNoDecode.getState().targetKey, 'uu-device:5900566');
  sessionNoDecode.close();
});

test('W0B-08 & W0B-09: honest empty initial selection, hidden E-Stop when unsupported, single lost CTA, PVE/VNC/Android auth modes & rejection keeps modal open while wiping secret input', async () => {
  // 1. Initial target picker does NOT fabricate local:primary
  const picker = createTargetPicker({
    async onTransientAuthSubmit(payload) {
      if (payload.mode === 'vnc' && payload.password === 'wrong-pass') {
        return { ok: false, error: 'vnc_auth_rejected' };
      }
      return { ok: true };
    },
  });
  assert.equal(Boolean(picker.getViewModel().selectedKey), false);

  // 2. Transient auth form: rejection keeps modal open with error while STILL wiping secret input synchronously
  picker.openTransientForm('remote_desktop', 'vnc:10.0.0.5:5900', { mode: 'vnc' });
  const secretEl = { value: 'wrong-pass' };
  const failSubmit = await picker.submitTransientForm({
    kind: 'remote_desktop',
    mode: 'vnc',
    fields: { host: '10.0.0.5', port: '5900', sshHost: 'bastion', password: secretEl.value },
    secretInputEls: [secretEl],
  });
  assert.equal(failSubmit.ok, false);
  assert.equal(secretEl.value, '', 'Secret DOM input must be wiped synchronously even on rejected auth');
  assert.ok(picker.getViewModel().activeTransientForm, 'Modal MUST remain open on backend rejection');
  assert.equal(picker.getViewModel().activeTransientForm.errorMessage, 'vnc_auth_rejected');

  // Android connect mode vs pair mode both accepted cleanly
  picker.openTransientForm('android_wireless', null, { mode: 'connect' });
  const okAndroid = await picker.submitTransientForm({
    kind: 'android_wireless',
    mode: 'connect',
    fields: { address: '192.168.1.42:5555' },
    secretInputEls: [],
  });
  assert.equal(okAndroid.ok, true);
  assert.equal(picker.getViewModel().activeTransientForm, null);

  // 3. Control badge & contextual strip in lost state & when E-Stop is unsupported
  const lostBadge = computeControlBadgeState({
    control: { holder: 'free', kind: 'soft' },
    sessionPhase: 'lost',
    emergencyStopSupported: false,
  });
  assert.equal(lostBadge.showTakeoverButton, false, 'Topbar must hide duplicate takeover/reconnect button in lost state');
  assert.equal(lostBadge.showEstopButton, false, 'E-Stop button must hide when runtime lacks emergency_stop');

  const lostPveCtx = computeContextualCapabilities(
    { key: 'pve:campus:103', kind: 'remote_desktop' },
    { sessionPhase: 'lost' },
  );
  assert.equal(lostPveCtx.actions.some((a) => a.id === 'rfb_reconnect'), false, 'Context bar must NOT show duplicate reconnect button when lostBanner owns primary CTA');
  assert.equal(lostPveCtx.writesDisabled, true);

  const lostPhoneCtx = computeContextualCapabilities(
    { key: 'phone:DEMO_PHONE_01', kind: 'android_phone' },
    { sessionPhase: 'lost' },
  );
  assert.equal(lostPhoneCtx.writesDisabled, true);
  assert.equal(lostPhoneCtx.actions.every((a) => a.disabled === true), true);

  // 4. W0B-09: dive-service handlePanelRequest('lifecycle') wipes transient secret fields in memory in finally even on throw
  const failingAdapter = createDeviceRuntimeAdapter({
    endpoint: '\\\\.\\pipe\\test-wipe',
    transport: {
      async exchange() { throw new Error('simulated_connect_fail'); },
    },
  });
  const svc = createDiveService({ deviceRuntimeAdapter: failingAdapter });
  const secretBody = {
    op: 'connect',
    target: 'vnc:127.0.0.1:5900',
    vncPassword: 'ephemeral-password',
    pairingCode: '123456',
    transientCredential: { password: 'nested-secret-password' },
  };
  const res = await svc.handlePanelRequest('lifecycle', secretBody, {}, { fromHumanPanel: true });
  assert.equal(res.ok, false);
  assert.equal(secretBody.vncPassword, undefined);
  assert.equal(secretBody.pairingCode, undefined);
  assert.equal(secretBody.transientCredential.password, undefined);
  await svc.dispose();

  // Secret persistence guard remains strict
  assert.throws(() => assertNoSecretFields({ vncPassword: 'abc' }), DeviceIpcError);
});

test('W0B-10: letterbox black bars strictly excluded (inside:false) & exact reversible mapping across 4 aspect ratios and 4 rotations', () => {
  // 1280x768 frame with 1024x768 content centered horizontally -> left black bar [0..128), right black bar (1152..1280]
  const letterboxGeom = {
    sourceWidth: 1280,
    sourceHeight: 768,
    contentRect: { x: 128, y: 0, width: 1024, height: 768 },
  };

  for (const rotation of [0, 90, 180, 270]) {
    const layout = computeProportionalStageLayout({
      stageWidth: 1440,
      stageHeight: 900,
      sourceWidth: letterboxGeom.sourceWidth,
      sourceHeight: letterboxGeom.sourceHeight,
      rotation,
      padding: 16,
    });
    const geom = { ...letterboxGeom, rotation };

    // Points inside the left black bar (native x=64, y=384) and right black bar (native x=1216, y=384)
    for (const [bx, by] of [[64, 384], [1216, 384]]) {
      const barSurface = nativePointToSurface(bx, by, layout, geom);
      const mapped = surfacePointToNative(barSurface.uiX, barSurface.uiY, layout, geom);
      assert.equal(mapped.inside, false, `Black bar native (${bx},${by}) at rot=${rotation} MUST return inside:false`);
    }

    // Points inside contentRect map cleanly with exact 0..1000 normalization & <0.5px inverse
    for (const [nx, ny, expectedNormX, expectedNormY] of [
      [128, 0, 0, 0],
      [640, 384, 500, 500],
      [1152, 768, 1000, 1000],
    ]) {
      const ptSurface = nativePointToSurface(nx, ny, layout, geom);
      const mapped = surfacePointToNative(ptSurface.uiX, ptSurface.uiY, layout, geom);
      assert.equal(mapped.inside, true, `Content native (${nx},${ny}) at rot=${rotation} MUST be inside`);
      assert.ok(Math.abs(mapped.nativeX - nx) < 0.5);
      assert.ok(Math.abs(mapped.nativeY - ny) < 0.5);
      assert.ok(Math.abs(mapped.norm1000X - expectedNormX) <= 1);
      assert.ok(Math.abs(mapped.norm1000Y - expectedNormY) <= 1);
    }
  }

  // Router emits 0 events when clicking black bar, and enforces paused / supportsSoftTakeover=false / no optimistic holder flip
  const emitted = [];
  const router = createInputRouter({ onEmitInput: (env) => emitted.push(env) });
  const layout0 = computeProportionalStageLayout({ stageWidth: 1440, stageHeight: 900, sourceWidth: 1280, sourceHeight: 768, rotation: 0, padding: 16 });
  router.setBinding({ subscriptionId: 'sub-lb', targetKey: 'phone:DEMO_PHONE_01', epoch: 5, geometryRev: 1, leaseEpoch: 2, supportsSoftTakeover: false });
  router.setControlState({ holder: 'agent', kind: 'soft', emergencyLatched: false });
  router.setSessionPhase('streaming');

  const barSurf = nativePointToSurface(64, 384, layout0, { ...letterboxGeom, rotation: 0 });
  assert.equal(router.handlePointerDown({ pointerId: 1, uiX: barSurf.uiX, uiY: barSurf.uiY, layout: layout0, geometry: { ...letterboxGeom, rotation: 0 } }).accepted, false);
  assert.equal(emitted.length, 0);

  // supportsSoftTakeover=false even on phone: prefix MUST NOT soft-preempt!
  const midSurf = nativePointToSurface(640, 384, layout0, { ...letterboxGeom, rotation: 0 });
  const downNoSoft = router.handlePointerDown({ pointerId: 2, uiX: midSurf.uiX, uiY: midSurf.uiY, layout: layout0, geometry: { ...letterboxGeom, rotation: 0 } });
  assert.equal(downNoSoft.accepted, false);
  assert.equal(downNoSoft.reason, 'takeover_required');
  assert.equal(emitted.length, 0);

  // Paused phase rejects input
  router.setSessionPhase('paused');
  assert.equal(router.handlePointerDown({ pointerId: 3, uiX: midSurf.uiX, uiY: midSurf.uiY, layout: layout0, geometry: { ...letterboxGeom, rotation: 0 } }).accepted, false);

  // overrideHumanTakeover three-way policy parity
  assert.equal(resolveOverrideHumanTakeoverPolicy(undefined, { isPhoneTarget: true, takeoverKind: 'soft' }).effective, true);
  assert.equal(resolveOverrideHumanTakeoverPolicy(false, { isPhoneTarget: true, takeoverKind: 'soft' }).effective, false);
  assert.equal(resolveOverrideHumanTakeoverPolicy(true, { isPhoneTarget: true, takeoverKind: 'manual_lock' }).effective, false);
  assert.equal(resolveOverrideHumanTakeoverPolicy(true, { isPhoneTarget: true, takeoverKind: 'soft', emergencyLatched: true }).effective, false);

  // Canonicalize target key check
  assert.equal(canonicalizeTargetKey('uuyc:5900566'), 'uu-device:5900566');
  assert.equal(canonicalizeTargetKey('android:DEMO_PHONE_01'), 'phone:DEMO_PHONE_01');
});

test('R2 P0-1 & P1-2: verbatim Rust handshake_ack.json auto-handshake with/without hostToken, E-Stop sync across E5/E12 blocking dive_act/panel.action/panel.windows(focus), auto callId/owner, one-time credentialRef, and failed/cancelled lifecycle rejection', async (t) => {
  const handshakeFixture = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'handshake_ack.json'), 'utf8'));
  const snapshotFixture = JSON.parse(await readFile(path.join(RUST_FIXTURES_DIR, 'snapshot_l0.json'), 'utf8'));
  let emergencyLatched = false;
  let lifecycleStatus = 'ready';
  let handshakeFails = false;
  const calls = [];
  const issuedRefs = [];

  const mockTransport = {
    async exchange(envelope) {
      const req = envelope?.request || envelope || {};
      calls.push({ op: req.op, hostToken: envelope?.host_token ?? null, req });
      if (req.op === 'handshake') {
        if (handshakeFails) {
          return { type: 'error', payload: { code: 'protocol_version_mismatch', message: 'version mismatch' } };
        }
        return {
          type: 'handshake_ack',
          payload: handshakeFixture,
        };
      }
      if (req.op === 'snapshot') {
        return {
          type: 'snapshot',
          payload: {
            ...snapshotFixture,
            emergency_latched: emergencyLatched,
            emergency_epoch: emergencyLatched ? 9 : 0,
          },
        };
      }
      if (req.op === 'lifecycle') {
        const lreq = req.request || {};
        return {
          type: 'lifecycle',
          payload: {
            call_id: lreq.call_id,
            target_key: lreq.target || 'vnc:10.0.0.5:5900',
            op: lreq.op,
            status: lifecycleStatus,
            ...(lifecycleStatus !== 'ready' ? { error_code: `mock_${lifecycleStatus}`, error_message: `Lifecycle ${lifecycleStatus}` } : {}),
            state: 'detached',
          },
        };
      }
      if (req.op === 'emergency_stop') {
        emergencyLatched = true;
        return {
          type: 'control_transition',
          payload: {
            emergency_latched: true,
            emergency_epoch: 9,
            revoked_epoch: 9,
          },
        };
      }
      if (req.op === 'clear_emergency_stop') {
        emergencyLatched = false;
        return {
          type: 'control_transition',
          payload: {
            emergency_latched: false,
            emergency_epoch: 10,
            revoked_epoch: 10,
          },
        };
      }
      return { type: 'error', payload: { code: 'unsupported_op', message: `unsupported op ${String(req.op)}` } };
    },
  };

  // 1. Wave 3B live Rust IPC methods MUST be exposed on the adapter
  const noTokenAdapter = createDeviceRuntimeAdapter({
    endpoint: '\\\\.\\pipe\\test-r2-notoken',
    transport: mockTransport,
  });
  assert.equal(typeof noTokenAdapter.observe, 'function');
  assert.equal(typeof noTokenAdapter.listWindows, 'function');
  assert.equal(typeof noTokenAdapter.watch, 'function');
  assert.equal(typeof noTokenAdapter.subscribeScreen, 'function');

  // Empty callId directly rejected at adapter boundary (matches Rust runtime.rs:1073-1085)
  await assert.rejects(
    () => noTokenAdapter.lifecycle({ target: 'vnc:10.0.0.5:5900', op: 'connect', owner: 'kiki', callId: '' }),
    (err) => err instanceof DeviceIpcError && err.code === 'invalid_request',
  );

  // 2. Legacy driver spy: MUST receive 0 calls for click AND focusWindow when adapter is mounted!
  let legacyClickCalls = 0;
  let legacyFocusCalls = 0;
  const legacyDriverStub = {
    backend: 'legacy-stub',
    async listMonitors() { return { monitors: [{ id: 'local:monitor-0', isPrimary: true, bounds: { x: 0, y: 0, width: 1920, height: 1080 } }] }; },
    async click() { legacyClickCalls += 1; return { ok: true }; },
    async focusWindow() { legacyFocusCalls += 1; return { ok: true }; },
    async restoreWindow() { legacyFocusCalls += 1; return { ok: true }; },
    async dispose() {},
  };
  const svcNoToken = createDiveService({
    deviceRuntimeAdapter: noTokenAdapter,
    localDriver: legacyDriverStub,
  });
  t.after(async () => { await svcNoToken.dispose().catch(() => {}); });

  // Handshake failure -> capabilities all false & emergency_stop rejected
  handshakeFails = true;
  const failedHsState = await svcNoToken.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });
  assert.equal(failedHsState.capabilities.emergencyStop, false);
  assert.equal(failedHsState.capabilities.lifecycle, false);
  const failedHsEstop = await svcNoToken.handlePanelRequest('emergency_stop', { latched: true }, {}, { fromHumanPanel: true });
  assert.equal(failedHsEstop.ok, false);
  assert.equal(failedHsEstop.code, 'unsupported_capability');

  // Auto-handshake with verbatim Rust handshake_ack.json WITHOUT hostToken: lifecycle=true, emergencyStop=false!
  handshakeFails = false;
  const noTokState = await svcNoToken.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });
  assert.equal(noTokState.capabilities.lifecycle, true, 'Verbatim handshake_ack.json lifecycle.v1 MUST negotiate lifecycle:true');
  assert.equal(noTokState.capabilities.emergencyStop, false, 'Without hostToken, emergencyStop MUST remain false');
  assert.equal(noTokState.capabilities.transientCredentials, false);
  const noTokEstop = await svcNoToken.handlePanelRequest('emergency_stop', { latched: true }, {}, { fromHumanPanel: true });
  assert.equal(noTokEstop.ok, false);
  assert.equal(noTokEstop.code, 'unsupported_capability');

  // Mounted runtime MUST route dive_act, panel.action, AND panel.windows(focus) strictly to Rust IPC without falling back to legacyDriver!
  const blockedAct = await svcNoToken.executeTool('dive_act', { actions: [{ kind: 'click', x: 500, y: 500 }] }, { agentId: 'agent-r2' });
  assert.equal(blockedAct.isError, true);
  assert.match(JSON.parse(blockedAct.output).code, /unsupported_op|unsupported_capability/);
  const blockedPanelAct = await svcNoToken.handlePanelRequest('action', { targetId: 'local:primary', action: { kind: 'click', x: 500, y: 500 } }, {}, { fromHumanPanel: true });
  assert.equal(blockedPanelAct.ok, false);
  assert.match(blockedPanelAct.code, /unsupported_op|unsupported_capability/);
  const blockedFocus = await svcNoToken.handlePanelRequest('windows', { action: 'focus', targetId: 'uu-device:5900566', hwnd: '0x9A120' }, {}, { fromHumanPanel: true });
  assert.equal(blockedFocus.ok, false);
  assert.match(blockedFocus.code, /unsupported_op|unsupported_capability/);
  assert.equal(legacyClickCalls, 0, 'Mounted adapter MUST NEVER split-brain fallback click to legacy localDriver');
  assert.equal(legacyFocusCalls, 0, 'Mounted adapter MUST NEVER split-brain fallback panel.windows(focus) to legacy localDriver');

  // Plaintext transient credential WITHOUT issueCredentialRef channel MUST fail honestly
  const callsBeforeCred = calls.length;
  const noCredBody = {
    op: 'connect',
    target: 'vnc:10.0.0.5:5900',
    transientCredential: { password: 'top-secret-password', sessionId: 'sess-1' },
  };
  const noCredRes = await svcNoToken.handlePanelRequest('lifecycle', noCredBody, {}, { fromHumanPanel: true });
  assert.equal(noCredRes.ok, false);
  assert.equal(noCredRes.code, 'transient_credential_channel_unavailable');
  assert.equal(calls.length, callsBeforeCred, 'Must NOT dispatch credential-less lifecycle when transient credential channel is unavailable');
  assert.equal(noCredBody.transientCredential.password, undefined, 'Secret must still be wiped on error');

  // 3. Real activate() + verbatim Rust handshake_ack.json WITH hostToken + issueCredentialRef (ZERO manual handshake() call!)
  const fullAdapter = createDeviceRuntimeAdapter({
    endpoint: '\\\\.\\pipe\\test-r2-full',
    hostToken: 'host-secret-token-123',
    transport: {
      async exchange(envelope) {
        const res = await mockTransport.exchange(envelope);
        if (res?.type === 'handshake_ack' && res.payload && Array.isArray(res.payload.capabilities)) {
          return {
            ...res,
            payload: {
              ...res.payload,
              capabilities: [...res.payload.capabilities, 'credentials.transient_ref.v1'],
            },
          };
        }
        return res;
      },
      async issueCredentialRef({ target, op, sessionId, secret }) {
        issuedRefs.push({ target, op, sessionId, hadSecret: Boolean(secret) });
        return `credref:${target}:${op}:${sessionId}`;
      },
    },
  });
  const svcFull = createDiveService({
    deviceRuntimeAdapter: fullAdapter,
    localDriver: legacyDriverStub,
  });
  t.after(async () => { await svcFull.dispose().catch(() => {}); });
  await svcFull.activate({});

  const fullState = await svcFull.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });
  assert.equal(fullState.capabilities.lifecycle, true);
  assert.equal(fullState.capabilities.emergencyStop, true, 'Verbatim handshake_ack.json + hostToken MUST negotiate emergencyStop:true');
  assert.equal(fullState.capabilities.transientCredentials, true);

  // Real emergency_stop latch & clear through panel RPC using verbatim handshake_ack.json
  const estopLatch = await svcFull.handlePanelRequest('emergency_stop', { latched: true, reason: 'r2_test' }, {}, { fromHumanPanel: true });
  assert.equal(estopLatch.ok, true);
  assert.equal(estopLatch.emergencyLatched, true);
  const estopClear = await svcFull.handlePanelRequest('emergency_stop', { latched: false }, {}, { fromHumanPanel: true });
  assert.equal(estopClear.ok, true);
  assert.equal(estopClear.emergencyLatched, false);

  // Auto-generated non-empty call_id + real owner + one-time credentialRef exchange
  const credBody = {
    op: 'connect',
    target: 'vnc:10.0.0.5:5900',
    sessionId: 'sess-42',
    transientCredential: { password: 'vnc-one-time-password' },
  };
  const credOk = await svcFull.handlePanelRequest('lifecycle', credBody, { agentId: 'human-ui' }, { fromHumanPanel: true });
  assert.equal(credOk.ok, true);
  assert.equal(issuedRefs.length, 1);
  assert.deepEqual(issuedRefs[0], { target: 'vnc:10.0.0.5:5900', op: 'connect', sessionId: 'sess-42', hadSecret: true });
  const lastLifecycleCall = calls.filter((c) => c.op === 'lifecycle').at(-1)?.req?.request;
  assert.equal(lastLifecycleCall.credential_ref, 'credref:vnc:10.0.0.5:5900:connect:sess-42');
  assert.equal(lastLifecycleCall.owner, 'human-ui');
  assert.ok(typeof lastLifecycleCall.call_id === 'string' && lastLifecycleCall.call_id.length > 4);
  assert.equal(credBody.transientCredential.password, undefined);

  // Tool lifecycle with omitted requestId auto-generates call_id & forwards agentId; select goes to adapter!
  const selRes = await svcFull.executeTool('dive_targets', { action: 'select', targetId: 'uu-device:5900566' }, { agentId: 'agent-7' });
  assert.equal(selRes.isError, undefined);
  const selectCall = calls.filter((c) => c.op === 'lifecycle' && c.req?.request?.op === 'select').at(-1)?.req?.request;
  assert.equal(selectCall.owner, 'agent-7');
  assert.ok(selectCall.call_id.startsWith('select-'));

  // Non-ready failure lifecycle statuses (`cancelled` / `failed` / `unknown`) MUST return ok:false / isError:true!
  for (const badStatus of ['cancelled', 'failed', 'unknown']) {
    lifecycleStatus = badStatus;
    const panelFail = await svcFull.handlePanelRequest('lifecycle', { op: 'connect', target: 'vnc:10.0.0.5:5900' }, {}, { fromHumanPanel: true });
    assert.equal(panelFail.ok, false, `Panel lifecycle status=${badStatus} MUST return ok:false`);
    assert.equal(panelFail.status, badStatus);
    const toolFail = await svcFull.executeTool('dive_targets', { action: 'connect', targetId: 'vnc:10.0.0.5:5900' }, { agentId: 'agent-7' });
    assert.equal(toolFail.isError, true, `Tool lifecycle status=${badStatus} MUST return isError:true`);
  }
  lifecycleStatus = 'ready';

  // E-Stop latched externally -> reading via E5/E12 immediately syncs emergencyState and blocks dive_act, panel.action, AND panel.windows(focus)!
  emergencyLatched = true;
  const slots = createDiveSlotHandlers(svcFull);
  await slots['E5:prompt-context']({ toolContext: 'cold' }, {});
  const actBlockedByEstop = await svcFull.executeTool('dive_act', { targetId: 'local:primary', actions: [{ kind: 'click', x: 500, y: 500 }] }, { agentId: 'agent-7' });
  assert.equal(actBlockedByEstop.isError, true);
  assert.equal(JSON.parse(actBlockedByEstop.output).code, 'emergency_stop_latched');
  const focusBlockedByEstop = await svcFull.handlePanelRequest('windows', { action: 'focus', targetId: 'uu-device:5900566', hwnd: '0x9A120' }, {}, { fromHumanPanel: true });
  assert.equal(focusBlockedByEstop.ok, false);
  assert.equal(focusBlockedByEstop.code, 'emergency_stop_latched');

  // Clear E-Stop -> dive_act & panel.windows(focus) route strictly to Rust IPC (NEVER split-brain legacy fallback)
  emergencyLatched = false;
  await slots['E12:server-gui-slots']({ kind: 'describe' }, {});
  const actUnsupported = await svcFull.executeTool('dive_act', { targetId: 'local:primary', actions: [{ kind: 'click', x: 500, y: 500 }] }, { agentId: 'agent-7' });
  assert.equal(actUnsupported.isError, true);
  assert.match(JSON.parse(actUnsupported.output).code, /unsupported_op|unsupported_capability/);
  assert.equal(legacyClickCalls, 0);
  assert.equal(legacyFocusCalls, 0);
});

test('R2 P0-3 & P1-1: local panel mouseDown/mouseUp hasCoords parity, openPanelStream phone policy passthrough, legacy UU/RFB key_down/key_up adaptation, honest UU focus & no dead cancel op', async (t) => {
  // 1. Local panel mouse_down (with coords) & mouse_up (without coords) pass explicit hasCoords
  const driverCalls = [];
  const localDriver = {
    backend: 'test-local-coords',
    async listMonitors() {
      return [{ id: 'local:monitor-0', isPrimary: true, name: 'Primary', bounds: { x: 0, y: 0, width: 1920, height: 1080 }, scaleFactor: 1 }];
    },
    async mouseDown(opts) { driverCalls.push({ op: 'mouseDown', ...opts }); return { ok: true }; },
    async mouseUp(opts) { driverCalls.push({ op: 'mouseUp', ...opts }); return { ok: true }; },
    async releaseAllInputs() { return { ok: true }; },
  };
  const localSvc = createDiveService({ localDriver });
  t.after(async () => { await localSvc.dispose().catch(() => {}); });

  await localSvc.handlePanelRequest('takeover', { targetId: 'local:primary', active: true }, {}, { fromHumanPanel: true });
  const downRes = await localSvc.handlePanelRequest('action', {
    targetId: 'local:primary',
    action: { kind: 'mouse_down', x: 500, y: 500, button: 'left' },
  }, {}, { fromHumanPanel: true });
  assert.equal(downRes.ok, true);
  const upRes = await localSvc.handlePanelRequest('action', {
    targetId: 'local:primary',
    action: { kind: 'mouse_up', button: 'left' },
  }, {}, { fromHumanPanel: true });
  assert.equal(upRes.ok, true);

  assert.equal(driverCalls[0].op, 'mouseDown');
  assert.equal(driverCalls[0].hasCoords, true);
  assert.ok(driverCalls[0].screenX > 900 && driverCalls[0].screenY > 500);
  assert.equal(driverCalls[1].op, 'mouseUp');
  assert.equal(driverCalls[1].hasCoords, false);
  assert.equal(driverCalls[1].screenX, 0);
  assert.equal(driverCalls[1].screenY, 0);

  // 2. Real loopback phone & legacy UU providers on isolated bus
  const busDir = await mkdtemp(path.join(os.tmpdir(), 'dive-r2-p11-'));
  t.after(async () => { await rm(busDir, { recursive: true, force: true }); });
  const deliveredActions = [];
  const providerSrv = await createCuaProviderServer({
    busDir,
    providerId: 'r2-mixed-provider',
    label: 'R2 Mixed Provider',
    prefixes: ['phone:', 'uu:'],
    handlers: {
      async listTargets() {
        return [
          {
            id: 'phone:DEMO_PHONE_01',
            label: 'Xiaomi 12S Ultra',
            kind: 'android_phone',
            dimensions: { width: 1080, height: 2400, scaleFactor: 1 },
            supportsSoftTakeover: true,
            capabilities: ['screenshot', 'click', 'drag', 'key', 'type'],
          },
          {
            id: 'uu:5900566',
            label: 'MacBook Air',
            kind: 'remote_desktop',
            dimensions: { width: 2536, height: 1650, scaleFactor: 1 },
            capabilities: ['screenshot', 'click', 'key', 'type'], // Legacy provider: NO key_down / key_up
          },
        ];
      },
      async observe() {
        return { ok: true, imageBuffer: PNG_1X1_BYTES, mimeType: 'image/png', width: 1080, height: 2400 };
      },
      async act(body) {
        deliveredActions.push(body);
        return { ok: true, executed: body.actions.length, results: body.actions.map((a) => ({ ok: true, kind: a.kind })) };
      },
      async takeover(body) {
        const active = Boolean(body?.takeoverActive ?? body?.active);
        return { ok: true, targetId: body?.targetId, takeoverActive: active, controlledBy: active ? 'human' : 'agent' };
      },
    },
  });
  t.after(async () => { await providerSrv.close(); });

  const mixedSvc = createDiveService({ env: { ...process.env, KIKI_CUA_BUS_DIR: busDir } });
  t.after(async () => { await mixedSvc.dispose().catch(() => {}); });
  await mixedSvc.executeTool('dive_targets', { action: 'refresh' }, {});

  // openPanelStream for phone MUST return control.policy.last_actor_wins: true!
  const streamCtrlMsgs = [];
  const abortCtrl = new AbortController();
  const streamSession = {
    bufferedAmount: 0,
    signal: abortCtrl.signal,
    sendText(tMsg) { streamCtrlMsgs.push(typeof tMsg === 'string' ? JSON.parse(tMsg) : tMsg); },
    sendBinary() {},
    close() {},
  };
  const opened = await mixedSvc.openPanelStream(
    'screen',
    { targetId: 'phone:DEMO_PHONE_01', headerFormat: 'epoch-u32-v2' },
    streamSession,
    {},
  );
  t.after(() => { abortCtrl.abort(); opened.onClose?.(); });
  assert.equal(opened.result.control.policy.last_actor_wins, true, 'openPanelStream MUST propagate policy.last_actor_wins=true for phone');
  opened.onText(JSON.stringify({ type: 'selectTarget', targetId: 'uu:5900566', epoch: 9 }));
  await new Promise((r) => setTimeout(r, 80));
  const boundMsg = streamCtrlMsgs.find((m) => m.type === 'bound' && m.targetId === 'uu:5900566');
  assert.ok(boundMsg?.control?.policy, 'bound event MUST include control.policy');
  assert.equal(boundMsg.control.policy.last_actor_wins, false);
  abortCtrl.abort();
  opened.onClose?.();

  // Legacy UU provider inputEnvelope key_down -> adapts to `key`, key_up -> smooth no-op release!
  await mixedSvc.handlePanelRequest('takeover', { targetId: 'uu:5900566', active: true }, {}, { fromHumanPanel: true });
  const keyDownRes = await mixedSvc.handlePanelRequest('action', {
    targetId: 'uu:5900566',
    inputEnvelope: { kind: 'key_down', targetId: 'uu:5900566', key: 'Enter', code: 'Enter' },
  }, {}, { fromHumanPanel: true });
  assert.equal(keyDownRes.ok, true);
  assert.equal(deliveredActions.at(-1).actions[0].kind, 'key');
  assert.equal(deliveredActions.at(-1).actions[0].key, 'Enter');

  const countBeforeKeyUp = deliveredActions.length;
  const keyUpRes = await mixedSvc.handlePanelRequest('action', {
    targetId: 'uu:5900566',
    inputEnvelope: { kind: 'key_up', targetId: 'uu:5900566', key: 'Enter', code: 'Enter' },
  }, {}, { fromHumanPanel: true });
  assert.equal(keyUpRes.ok, true);
  assert.equal(keyUpRes.adaptedRelease, true);
  assert.equal(deliveredActions.length, countBeforeKeyUp, 'key_up on legacy key-only provider must not fail with unsupported_action');

  // 3. Honest UU Focus button & dead `cancel` removal (capability name alone without real handle MUST NOT show Focus)
  const detachedUuCtx = computeContextualCapabilities(
    { key: 'uu-device:7788990', kind: 'remote_desktop', connection: { phase: 'detached' }, caps: { supported: ['windows_focus'] } },
    { windowRescueSupported: true },
  );
  assert.equal(detachedUuCtx.actions.some((a) => a.id === 'uu_focus'), false, 'Detached UU without window handle MUST hide Focus Window even if caps lists windows_focus');
  const liveUuCtx = computeContextualCapabilities(
    { key: 'uu-device:5900566', kind: 'remote_desktop', connection: { phase: 'ready', live_ref: '0x9A120' } },
    { windowRescueSupported: true },
  );
  assert.equal(liveUuCtx.actions.some((a) => a.id === 'uu_focus'), true, 'Bound UU with live_ref MUST show Focus Window');

  assert.deepEqual(computeRowActions({ key: 'vnc:10.0.0.5:5900', kind: 'remote_desktop', connection: { phase: 'connecting' } }), []);
  assert.deepEqual(computeRowActions({ key: 'vnc:10.0.0.5:5900', kind: 'remote_desktop', connection: { phase: 'verifying' } }), []);
});

test('R2 P1-3 & P0-2: 8.3MiB real DecompressionStream Deflate without deadlock, same-epoch seq monotonic commit guard, zero-base H.264 gap detection, and external selected sync', async () => {
  // 1. Real 1920x1080 RGBA (8,294,400 bytes) compressed with zlib.deflateSync & inflated via default DecompressionStream('deflate')
  const w = 1920;
  const h = 1080;
  const bigRgba = new Uint8Array(w * h * 4);
  for (let i = 0; i < bigRgba.length; i += 4) {
    bigRgba[i] = 0x12;
    bigRgba[i + 1] = 0x34;
    bigRgba[i + 2] = 0x56;
    bigRgba[i + 3] = 0xff;
  }
  const bigDeflated = new Uint8Array(deflateSync(bigRgba));
  const bigPayload = packRectV1Payload({ fbWidth: w, fbHeight: h, rects: [{ x: 0, y: 0, width: w, height: h, encoding: RECT_DEFLATE_RGBA, data: bigDeflated }] });
  const bigFb = new RectFramebuffer(); // Uses real defaultInflateDeflate (DecompressionStream)
  const bigRes = await bigFb.applyFrame({
    header: { epoch: 1, seq: 1, baseSeq: 0, isFullFrame: true },
    payload: bigPayload,
  });
  assert.equal(bigRes.ok, true, '1920x1080 (8.3 MiB) Deflate MUST complete without backpressure deadlock');
  assert.equal(bigRes.width, w);
  assert.equal(bigRes.height, h);
  assert.equal(bigRes.rgba[0], 0x12);
  assert.equal(bigRes.rgba[bigRes.rgba.length - 2], 0x56);

  // 2. Same-epoch out-of-order async Deflate: slow FULL seq=30 MUST NOT overwrite newer FULL seq=31!
  let releaseSeq30;
  const seq30Gate = new Promise((r) => { releaseSeq30 = r; });
  const red2x2 = new Uint8Array(2 * 2 * 4).fill(0);
  const green2x2 = new Uint8Array(2 * 2 * 4).fill(0);
  for (let i = 0; i < 16; i += 4) { red2x2[i] = 255; red2x2[i + 3] = 255; green2x2[i + 1] = 255; green2x2[i + 3] = 255; }
  const raceFb = new RectFramebuffer({
    async inflate(bytes) {
      if (bytes[0] === 30) {
        await seq30Gate;
        return red2x2;
      }
      return green2x2;
    },
  });
  const p30 = packRectV1Payload({ fbWidth: 2, fbHeight: 2, rects: [{ x: 0, y: 0, width: 2, height: 2, encoding: RECT_DEFLATE_RGBA, data: new Uint8Array([30]) }] });
  const p31 = packRectV1Payload({ fbWidth: 2, fbHeight: 2, rects: [{ x: 0, y: 0, width: 2, height: 2, encoding: RECT_DEFLATE_RGBA, data: new Uint8Array([31]) }] });

  const pending30 = raceFb.applyFrame({ header: { epoch: 5, seq: 30, baseSeq: 0, isFullFrame: true }, payload: p30 });
  const committed31 = await raceFb.applyFrame({ header: { epoch: 5, seq: 31, baseSeq: 0, isFullFrame: true }, payload: p31 });
  assert.equal(committed31.ok, true);
  assert.equal(raceFb.lastSeq, 31);
  assert.equal(raceFb.rgba[1], 255);

  releaseSeq30();
  const late30 = await pending30;
  assert.equal(late30.ok, false);
  assert.equal(late30.reason, 'stale_seq_after_inflate');
  assert.equal(raceFb.lastSeq, 31, 'Slow seq=30 MUST NOT rollback lastSeq');
  assert.equal(raceFb.rgba[0], 0, 'Slow seq=30 red pixels MUST NOT overwrite seq=31 green pixels');
  assert.equal(raceFb.rgba[1], 255);

  // 3. H.264 zero-base (baseSeq===0) sequence gap detection: 10 (IDR) -> 11 (P ok) -> 13 (P gap -> reject & request IDR!)
  const spsPpsIdr = new Uint8Array([
    0, 0, 0, 1, 0x67, 0x64, 0x00, 0x20,
    0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80,
    0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
  ]);
  const pSlice = new Uint8Array([0, 0, 0, 1, 0x41, 0x9a, 0x22]);
  const decoded = [];
  const kfReqs = [];
  class MockVD {
    constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; }
    static async isConfigSupported() { return { supported: true }; }
    configure() { this.state = 'configured'; }
    decode(chunk) { decoded.push(chunk); this.init.output({ displayWidth: 1080, displayHeight: 2400, close() {} }); }
    close() { this.state = 'closed'; }
  }
  class MockEVC { constructor(init) { Object.assign(this, init); } }
  const h264Sink = createFrameSink({
    VideoDecoderCtor: MockVD,
    EncodedVideoChunkCtor: MockEVC,
    onRequestKeyframe: (r) => kfReqs.push(r),
  });
  h264Sink.resetForTargetSwitch(20);
  const r10 = await h264Sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb', flags: MEDIA_FLAGS.CONFIG | MEDIA_FLAGS.KEYFRAME, epoch: 20, seq: 10, baseSeq: 0, ptsUs: 1000,
  }, spsPpsIdr)));
  assert.equal(r10.ok, true);
  const r11 = await h264Sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb', flags: 0, epoch: 20, seq: 11, baseSeq: 0, ptsUs: 2000,
  }, pSlice)));
  assert.equal(r11.ok, true);
  const r13 = await h264Sink.pushFrame(decodeMediaFrameV2(encodeMediaFrameV2({
    kind: 'h264-annexb', flags: 0, epoch: 20, seq: 13, baseSeq: 0, ptsUs: 4000,
  }, pSlice)));
  assert.equal(r13.ok, false);
  assert.equal(r13.reason, 'h264_seq_gap');
  assert.equal(decoded.length, 2, 'Zero-base H.264 gap (11->13) MUST NOT feed corrupt P-frame to VideoDecoder');
  assert.equal(kfReqs.length, 1);

  // 4. Real preview-shell DOM click test: external selection switch A -> B + click rendered phone Back button -> B receives 1 Back, A receives 0, zero TypeError!
  const byId = new Map();
  const makeFakeEl = (tag = 'div', id = '') => {
    const listeners = new Map();
    const el = {
      tagName: String(tag).toUpperCase(),
      id,
      className: '',
      type: '',
      value: '',
      placeholder: '',
      textContent: '',
      hidden: false,
      disabled: false,
      dataset: {},
      style: { setProperty() {} },
      children: [],
      classList: { toggle() {}, add() {}, remove() {} },
      setAttribute() {},
      toggleAttribute(name, force) { this[name] = Boolean(force); },
      getBoundingClientRect() { return { left: 0, top: 0, width: 1280, height: 800 }; },
      getContext() { return null; },
      focus() {},
      appendChild(child) { this.children.push(child); return child; },
      append(...nodes) { this.children.push(...nodes); },
      replaceChildren(...nodes) { this.children = [...nodes]; },
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(fn);
      },
      removeEventListener() {},
      click() {
        for (const fn of listeners.get('click') || []) fn({ preventDefault() {}, stopPropagation() {} });
      },
      querySelector(sel) {
        if (sel.startsWith('#')) {
          const want = sel.slice(1);
          return byId.get(want) || null;
        }
        return null;
      },
    };
    if (id) byId.set(id, el);
    return el;
  };
  const rootEl = makeFakeEl('div', 'root');
  for (const id of [
    'targetTrigger', 'statusDot', 'protoTag', 'targetName', 'resMeta',
    'connToggleBtn', 'controlBadge', 'takeoverBtn', 'estopBtn',
    'gridBtn', 'liveBtn', 'refreshBtn', 'contextBar', 'stage',
    'deviceFrame', 'screenSurface', 'screenCanvas', 'gridSvg',
    'lostBanner', 'lostBannerTitle', 'lostBannerSub', 'lostReconnectBtn',
    'pickerPopover', 'pickerSearch', 'pickerList', 'addAndroidBtn', 'addVncBtn',
    'modalBackdrop', 'modalTitle', 'modalBody', 'modalFoot', 'modalCloseBtn',
    'telemetryLine', 'coordReadout',
  ]) {
    makeFakeEl('div', id);
  }
  const prevDoc = globalThis.document;
  const prevWin = globalThis.window;
  globalThis.document = {
    documentElement: makeFakeEl('html'),
    createElement: (tag) => makeFakeEl(tag),
    createElementNS: (_ns, tag) => makeFakeEl(tag),
    addEventListener() {},
    removeEventListener() {},
  };
  globalThis.window = {
    addEventListener() {},
    removeEventListener() {},
  };

  let activeBackendSelected = 'phone:probeA';
  const receivedContextActions = [];
  const phoneRecords = [
    {
      key: 'phone:probeA',
      kind: 'android_phone',
      label: 'Phone A',
      presence: 'online',
      connection: { phase: 'ready', generation: 1 },
      control: { holder: 'free', kind: 'soft', epoch: 1, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
      geometry: { rev: 1, source_px: [1080, 2400] },
    },
    {
      key: 'phone:probeB',
      kind: 'android_phone',
      label: 'Phone B',
      presence: 'online',
      connection: { phase: 'ready', generation: 1 },
      control: { holder: 'free', kind: 'soft', epoch: 1, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
      geometry: { rev: 1, source_px: [1080, 2400] },
    },
  ];
  let streamCtrlCb = null;
  let boundTarget = 'phone:probeA';
  const shellTransport = {
    isStandalone: () => false,
    async call(action, params) {
      if (action === 'state') {
        return {
          ok: true,
          capabilities: { emergencyStop: false, lifecycle: true, windowRescue: false },
          snapshot: {
            rev: 1,
            selected: activeBackendSelected,
            emergency_latched: false,
            emergency_epoch: 0,
            records: phoneRecords,
          },
        };
      }
      if (action === 'action') {
        receivedContextActions.push(params);
        return { ok: true, targetId: params.targetId };
      }
      return { ok: true };
    },
    async openScreenStream(offer, cbs) {
      streamCtrlCb = cbs.onControl;
      boundTarget = offer.targetId;
      return {
        supportsInPlaceBind: true,
        headerFormat: 'dive.screen.v2',
        initialReady: {
          subscriptionId: 'sub-dom',
          targetKey: boundTarget,
          epoch: 1,
          actualCodec: 'png',
          headerFormat: 'dive.screen.v2',
          control: { holder: 'free', kind: 'soft', epoch: 1, policy: { last_actor_wins: true } },
        },
        sendControl(msg) {
          if (msg.type === 'bind') {
            boundTarget = msg.target;
            streamCtrlCb?.(encodeControlMessage({
              type: 'bound',
              targetKey: msg.target,
              epoch: msg.expectedEpoch || 2,
              control: { holder: 'free', kind: 'soft', epoch: 2, policy: { last_actor_wins: true } },
            }));
          }
          return { ok: true };
        },
        close() {},
      };
    },
  };

  try {
    const shell = mountDivePreviewShell(rootEl, { transport: shellTransport, locale: 'zh-CN' });
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(shell.session.getState().targetKey, 'phone:probeA');

    // Externally select B -> refreshCatalog switches header, session, AND context bar to B
    activeBackendSelected = 'phone:probeB';
    await shell.refreshCatalog();
    assert.equal(shell.session.getState().targetKey, 'phone:probeB');
    assert.equal(byId.get('targetName').textContent, 'Phone B');

    // Click the ACTUAL rendered DOM "返回" button inside #contextBar!
    const backBtn = byId.get('contextBar').children.find((c) => c.textContent === '返回');
    assert.ok(backBtn, 'Rendered #contextBar MUST contain phone 返回 button');
    backBtn.click();
    await new Promise((r) => setTimeout(r, 20));

    const bBacks = receivedContextActions.filter((a) => a.targetId === 'phone:probeB' && a.action?.kind === 'key' && a.action?.key === 'Back');
    const aBacks = receivedContextActions.filter((a) => a.targetId === 'phone:probeA');
    assert.equal(bBacks.length, 1, 'Clicking rendered DOM Back button after external select B MUST deliver 1 Back to B');
    assert.equal(aBacks.length, 0, 'Target A MUST receive 0 actions after external select B');
    shell.dispose();
  } finally {
    globalThis.document = prevDoc;
    globalThis.window = prevWin;
  }
});

test('A3: Preview target select failure retains effective target with error banner, takeover failure does not flip control badge, and state errors are visible', async () => {
  const byId = new Map();
  const makeFakeEl = (tag = 'div', id = '') => {
    const listeners = new Map();
    const el = {
      tagName: tag.toUpperCase(),
      id,
      className: '',
      textContent: '',
      value: '',
      placeholder: '',
      type: '',
      hidden: false,
      disabled: false,
      dataset: {},
      style: { setProperty() {} },
      children: [],
      classList: {
        _set: new Set(),
        toggle(cls, force) {
          if (force === undefined) {
            if (this._set.has(cls)) this._set.delete(cls);
            else this._set.add(cls);
          } else if (force) this._set.add(cls);
          else this._set.delete(cls);
        },
        contains(cls) { return this._set.has(cls); },
      },
      setAttribute() {},
      toggleAttribute(name, force) { if (name === 'hidden') el.hidden = Boolean(force); },
      getBoundingClientRect() { return { left: 0, top: 0, width: 640, height: 480 }; },
      getContext() { return null; },
      focus() {},
      appendChild(child) { el.children.push(child); return child; },
      append(...nodes) { el.children.push(...nodes); },
      replaceChildren(...nodes) { el.children = [...nodes]; },
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(fn);
      },
      click() {
        for (const fn of (listeners.get('click') || [])) {
          fn({ preventDefault() {}, stopPropagation() {} });
        }
      },
      querySelector(sel) {
        if (sel.startsWith('#')) return byId.get(sel.slice(1)) || null;
        return null;
      },
    };
    if (id) byId.set(id, el);
    return el;
  };
  const rootEl = makeFakeEl('div', 'root');
  for (const id of [
    'targetTrigger', 'statusDot', 'protoTag', 'targetName', 'resMeta',
    'connToggleBtn', 'controlBadge', 'takeoverBtn', 'estopBtn',
    'gridBtn', 'liveBtn', 'refreshBtn', 'contextBar', 'stage',
    'deviceFrame', 'screenSurface', 'screenCanvas', 'gridSvg',
    'lostBanner', 'lostBannerTitle', 'lostBannerSub', 'lostReconnectBtn',
    'pickerPopover', 'pickerSearch', 'pickerList', 'addAndroidBtn', 'addVncBtn',
    'modalBackdrop', 'modalTitle', 'modalBody', 'modalFoot', 'modalCloseBtn',
    'telemetryLine', 'coordReadout',
  ]) {
    makeFakeEl('div', id);
  }
  const prevDoc = globalThis.document;
  const prevWin = globalThis.window;
  globalThis.document = {
    documentElement: makeFakeEl('html'),
    createElement: (tag) => makeFakeEl(tag),
    createElementNS: (_ns, tag) => makeFakeEl(tag),
    addEventListener() {},
    removeEventListener() {},
  };
  globalThis.window = {
    addEventListener() {},
    removeEventListener() {},
  };

  let failState = false;
  let failSelect = true;
  let failTakeover = true;
  const takeoverCalls = [];
  const phoneRecords = [
    {
      key: 'phone:probeA',
      kind: 'android_phone',
      label: 'Phone A',
      presence: 'online',
      connection: { phase: 'ready', generation: 1 },
      control: { holder: 'free', kind: 'soft', epoch: 1, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
      geometry: { rev: 1, source_px: [1080, 2400] },
    },
    {
      key: 'phone:probeB',
      kind: 'android_phone',
      label: 'Phone B',
      presence: 'online',
      connection: { phase: 'ready', generation: 1 },
      control: { holder: 'free', kind: 'soft', epoch: 1, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
      geometry: { rev: 1, source_px: [1080, 2400] },
    },
  ];
  const shellTransport = {
    isStandalone: () => false,
    async call(action, params) {
      if (action === 'state') {
        if (failState) throw new Error('ipc_state_disconnected');
        return {
          ok: true,
          capabilities: { emergencyStop: false, lifecycle: true, windowRescue: false },
          snapshot: {
            rev: 1,
            selected: 'phone:probeA',
            emergency_latched: false,
            emergency_epoch: 0,
            records: phoneRecords,
          },
        };
      }
      if (action === 'select') {
        if (failSelect) {
          return { ok: false, code: 'target_offline', message: 'Phone B disconnected during switch' };
        }
        return { ok: true, targetId: params.targetId };
      }
      if (action === 'takeover') {
        takeoverCalls.push(params);
        if (failTakeover) {
          return { ok: false, code: 'cleanup_pending', cleanupPending: true, message: 'Remote cleanup confirmation pending' };
        }
        return {
          ok: true,
          targetId: params.targetId,
          takeoverActive: params.active,
          control: { holder: params.active ? 'human' : 'free', kind: params.active ? 'manual_lock' : 'soft', epoch: 2 },
        };
      }
      return { ok: true };
    },
    async openScreenStream(offer) {
      return {
        supportsInPlaceBind: true,
        headerFormat: 'dive.screen.v2',
        initialReady: {
          subscriptionId: 'sub-a3',
          targetKey: offer.targetId,
          epoch: 1,
          actualCodec: 'png',
          headerFormat: 'dive.screen.v2',
          control: { holder: 'free', kind: 'soft', epoch: 1, policy: { last_actor_wins: true } },
        },
        sendControl() { return { ok: true }; },
        close() {},
      };
    },
  };

  try {
    const shell = mountDivePreviewShell(rootEl, { transport: shellTransport, locale: 'en' });
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(shell.picker.getViewModel().selectedKey, 'phone:probeA');
    assert.equal(shell.session.getState().targetKey, 'phone:probeA');
    assert.equal(byId.get('lostBanner').hidden, true);

    // 1. Target select failure: retains phone:probeA, does NOT switch stream, and shows target+reason+Retry!
    const selFail = await shell.picker.selectTarget('phone:probeB');
    assert.equal(selFail.ok, false);
    assert.equal(shell.picker.getViewModel().selectedKey, 'phone:probeA', 'Rejected select MUST retain previous selectedKey');
    assert.equal(shell.session.getState().targetKey, 'phone:probeA', 'Rejected select MUST NOT switch active stream');
    assert.equal(byId.get('lostBanner').hidden, false, 'Error banner must become visible on select failure');
    assert.match(byId.get('lostBannerSub').textContent, /phone:probeB/);
    assert.match(byId.get('lostBannerSub').textContent, /Phone B disconnected during switch/);
    assert.equal(byId.get('lostReconnectBtn').hidden, false);

    // 2. Manual takeover failure: control badge stays Free (NOT Human Lock), shows cleanup pending + retry CTA!
    byId.get('takeoverBtn').click();
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(takeoverCalls.length, 1);
    assert.equal(shell.picker.getViewModel().selectedRecord.control.holder, 'free', 'Failed takeover MUST NOT flip control holder to human');
    assert.equal(byId.get('controlBadge').textContent, 'Free');
    assert.equal(byId.get('lostBanner').hidden, false);
    assert.match(byId.get('lostBannerTitle').textContent, /Cleanup Pending/i);
    assert.match(byId.get('lostBannerSub').textContent, /Remote cleanup confirmation pending/);
    assert.equal(byId.get('lostReconnectBtn').textContent, 'Retry Cleanup');

    // Retry cleanup succeeds -> clears banner and updates badge to Human Lock!
    failTakeover = false;
    byId.get('lostReconnectBtn').click();
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(takeoverCalls.length, 2);
    assert.equal(takeoverCalls[1].retryCleanup, true, 'Retry CTA must forward retryCleanup=true');
    assert.equal(byId.get('controlBadge').textContent, 'Human Lock');
    assert.equal(byId.get('lostBanner').hidden, true);

    // 3. `state` exception -> visibly rendered instead of silent redraw!
    failState = true;
    await shell.refreshCatalog();
    assert.equal(byId.get('lostBanner').hidden, false, 'State exception MUST show visible error banner');
    assert.match(byId.get('lostBannerSub').textContent, /ipc_state_disconnected/);

    shell.dispose();
  } finally {
    globalThis.document = prevDoc;
    globalThis.window = prevWin;
  }
});

test('UX-01+UX-03: Retry stays bound to original failed target, monotonic switch discards stale slow select, real cleanup_unconfirmed keeps human lock active, and first state retry opens stream', async () => {
  const makeDom = () => {
    const byId = new Map();
    const makeFakeEl = (tag = 'div', id = '') => {
      const listeners = new Map();
      const el = {
        tagName: tag.toUpperCase(),
        id,
        className: '',
        textContent: '',
        value: '',
        placeholder: '',
        type: '',
        hidden: false,
        disabled: false,
        dataset: {},
        style: { setProperty() {} },
        children: [],
        classList: {
          _set: new Set(),
          toggle(cls, force) {
            if (force === undefined) {
              if (this._set.has(cls)) this._set.delete(cls);
              else this._set.add(cls);
            } else if (force) this._set.add(cls);
            else this._set.delete(cls);
          },
          contains(cls) { return this._set.has(cls); },
        },
        setAttribute() {},
        toggleAttribute(name, force) { if (name === 'hidden') el.hidden = Boolean(force); },
        getBoundingClientRect() { return { left: 0, top: 0, width: 640, height: 480 }; },
        getContext() { return null; },
        focus() {},
        appendChild(child) { el.children.push(child); return child; },
        append(...nodes) { el.children.push(...nodes); },
        replaceChildren(...nodes) { el.children = [...nodes]; },
        addEventListener(type, fn) {
          if (!listeners.has(type)) listeners.set(type, []);
          listeners.get(type).push(fn);
        },
        removeEventListener() {},
        click() {
          for (const fn of (listeners.get('click') || [])) {
            fn({ preventDefault() {}, stopPropagation() {} });
          }
        },
        querySelector(sel) {
          if (sel.startsWith('#')) return byId.get(sel.slice(1)) || null;
          return null;
        },
      };
      if (id) byId.set(id, el);
      return el;
    };
    const rootEl = makeFakeEl('div', 'root');
    for (const id of [
      'targetTrigger', 'statusDot', 'protoTag', 'targetName', 'resMeta',
      'connToggleBtn', 'controlBadge', 'takeoverBtn', 'estopBtn',
      'gridBtn', 'liveBtn', 'refreshBtn', 'contextBar', 'stage',
      'deviceFrame', 'screenSurface', 'screenCanvas', 'gridSvg',
      'lostBanner', 'lostBannerTitle', 'lostBannerSub', 'lostReconnectBtn',
      'pickerPopover', 'pickerSearch', 'pickerList', 'addAndroidBtn', 'addVncBtn',
      'modalBackdrop', 'modalTitle', 'modalBody', 'modalFoot', 'modalCloseBtn',
      'telemetryLine', 'coordReadout',
    ]) {
      makeFakeEl('div', id);
    }
    return { rootEl, byId, makeFakeEl };
  };

  const prevDoc = globalThis.document;
  const prevWin = globalThis.window;

  const phoneRecords = [
    {
      key: 'phone:probeA',
      kind: 'android_phone',
      label: 'Phone A',
      presence: 'online',
      connection: { phase: 'ready', generation: 1 },
      control: { holder: 'free', kind: 'soft', epoch: 1, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
      geometry: { rev: 1, source_px: [1080, 2400] },
    },
    {
      key: 'phone:probeB',
      kind: 'android_phone',
      label: 'Phone B',
      presence: 'online',
      connection: { phase: 'ready', generation: 1 },
      control: { holder: 'free', kind: 'soft', epoch: 1, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
      geometry: { rev: 1, source_px: [1080, 2400] },
    },
  ];

  // Part 1: UX-01 Retry target binding + UX-03 real dive-service takeover_cleanup_unconfirmed contract + overlapping A->B->A switch
  {
    const { rootEl, byId, makeFakeEl } = makeDom();
    globalThis.document = {
      documentElement: makeFakeEl('html'),
      createElement: (tag) => makeFakeEl(tag),
      createElementNS: (_ns, tag) => makeFakeEl(tag),
      addEventListener() {},
      removeEventListener() {},
    };
    globalThis.window = { addEventListener() {}, removeEventListener() {} };

    let serverSelected = 'phone:probeA';
    const takeoverCalls = [];
    let releaseSlowSelectB = null;
    let delayNextSelectB = false;
    let streamTarget = 'phone:probeA';
    let streamCtrlCb = null;

    const transport = {
      isStandalone: () => false,
      async call(action, params) {
        if (action === 'state') {
          return {
            ok: true,
            capabilities: { emergencyStop: false, lifecycle: true, windowRescue: false },
            snapshot: {
              rev: 1,
              selected: serverSelected,
              emergency_latched: false,
              emergency_epoch: 0,
              records: phoneRecords,
            },
          };
        }
        if (action === 'select') {
          if (params.targetId === 'phone:probeB' && delayNextSelectB) {
            delayNextSelectB = false;
            await new Promise((resolve) => { releaseSlowSelectB = resolve; });
            return { ok: true, targetId: 'phone:probeB' };
          }
          serverSelected = params.targetId;
          return { ok: true, targetId: params.targetId };
        }
        if (action === 'takeover') {
          takeoverCalls.push(params);
          if (takeoverCalls.length === 1) {
            // Exact dive-service.mjs real cleanup-unconfirmed payload!
            return {
              ok: false,
              error: 'takeover_cleanup_unconfirmed',
              cleanupConfirmed: false,
              localLocked: true,
              takeoverActive: true,
              controlledBy: 'human',
              message: 'Local human takeover lock is active, but remote cleanup could not be confirmed',
            };
          }
          return {
            ok: true,
            targetId: params.targetId,
            takeoverActive: true,
            cleanupConfirmed: true,
            control: { holder: 'human', kind: 'manual_lock', epoch: 3 },
          };
        }
        return { ok: true };
      },
      async openScreenStream(offer, cbs) {
        streamCtrlCb = cbs.onControl;
        streamTarget = offer.targetId;
        return {
          supportsInPlaceBind: true,
          headerFormat: 'dive.screen.v2',
          initialReady: {
            subscriptionId: 'sub-ux01',
            targetKey: streamTarget,
            epoch: 1,
            actualCodec: 'png',
            headerFormat: 'dive.screen.v2',
            control: { holder: 'free', kind: 'soft', epoch: 1, policy: { last_actor_wins: true } },
          },
          sendControl(msg) {
            if (msg.type === 'bind') {
              streamTarget = msg.target;
              streamCtrlCb?.(encodeControlMessage({
                type: 'bound',
                targetKey: msg.target,
                epoch: msg.expectedEpoch || 2,
                control: { holder: 'free', kind: 'soft', epoch: 2, policy: { last_actor_wins: true } },
              }));
            }
            return { ok: true };
          },
          close() {},
        };
      },
    };

    try {
      const shell = mountDivePreviewShell(rootEl, { transport, locale: 'en' });
      await new Promise((r) => setTimeout(r, 30));
      assert.equal(shell.picker.getViewModel().selectedKey, 'phone:probeA');

      // 1a. Trigger takeover on A -> returns real takeover_cleanup_unconfirmed with localLocked=true
      byId.get('takeoverBtn').click();
      await new Promise((r) => setTimeout(r, 30));
      assert.equal(takeoverCalls.length, 1);
      assert.equal(takeoverCalls[0].targetId, 'phone:probeA');
      assert.equal(
        shell.picker.getViewModel().selectedRecord.control.holder,
        'human',
        'UX-03: localLocked=true / takeoverActive=true MUST surface human lock active even while cleanup is unconfirmed',
      );
      assert.equal(byId.get('controlBadge').textContent, 'Human Lock');
      assert.equal(byId.get('lostBanner').hidden, false);
      assert.match(byId.get('lostBannerTitle').textContent, /Cleanup Pending/i);
      assert.equal(byId.get('lostReconnectBtn').textContent, 'Retry Cleanup');

      // 1b. Before clicking Retry, switch selection to B, then click Retry -> MUST still target A with retryCleanup=true!
      const swB = await shell.picker.selectTarget('phone:probeB');
      assert.equal(swB.ok, true);
      assert.equal(shell.picker.getViewModel().selectedKey, 'phone:probeB');
      // Now trigger a failure on B, switch back to A, and verify Retry targets B (not A)!
      await shell.picker.selectTarget('phone:probeA');
      byId.get('takeoverBtn').click();
      await new Promise((r) => setTimeout(r, 30));
      // Reset takeoverCalls to test exact cross-target retry binding:
      // Switch to B while banner from A's cleanup failure is visible (simulate delayed A failure):
      // Re-run with fresh banner on A:
      takeoverCalls.length = 0;
      const origCall = transport.call;
      let forceCleanupFail = true;
      transport.call = async (action, params) => {
        if (action === 'takeover') {
          takeoverCalls.push(params);
          if (forceCleanupFail) {
            forceCleanupFail = false;
            return {
              ok: false,
              error: 'takeover_cleanup_unconfirmed',
              cleanupConfirmed: false,
              localLocked: true,
              takeoverActive: true,
              controlledBy: 'human',
              message: 'Cleanup pending on A',
            };
          }
          return {
            ok: true,
            targetId: params.targetId,
            takeoverActive: true,
            cleanupConfirmed: true,
            control: { holder: 'human', kind: 'manual_lock', epoch: 4 },
          };
        }
        return origCall(action, params);
      };
      // Release lock on A so takeoverBtn toggles ON again
      shell.picker.updateTargetControl('phone:probeA', { holder: 'free', kind: 'soft', epoch: 2 });
      byId.get('takeoverBtn').click();
      await new Promise((r) => setTimeout(r, 25));
      assert.equal(takeoverCalls.length, 1);
      assert.equal(takeoverCalls[0].targetId, 'phone:probeA');
      // Switch active target to B WITHOUT clearing banner manually (or verify retry stays bound to A)
      // Simulate delayed select/refresh changing selectedKey to B while A's retry CTA is still bound to A:
      shell.picker.applySnapshot({
        rev: 2,
        selected: 'phone:probeB',
        emergency_latched: false,
        emergency_epoch: 0,
        records: phoneRecords,
      });
      assert.equal(shell.picker.getViewModel().selectedKey, 'phone:probeB');
      byId.get('lostReconnectBtn').click();
      await new Promise((r) => setTimeout(r, 25));
      assert.equal(takeoverCalls.length, 2);
      assert.equal(
        takeoverCalls[1].targetId,
        'phone:probeA',
        'UX-01: Retry Cleanup CTA MUST stay bound to original failed target phone:probeA, NEVER phone:probeB',
      );
      assert.equal(takeoverCalls[1].retryCleanup, true, 'UX-03: Retry Cleanup CTA MUST pass retryCleanup=true');

      // 1c. UX-01 overlapping A -> slow B -> A switch: releasing slow B MUST NOT overwrite picker or stream!
      await shell.picker.selectTarget('phone:probeA');
      assert.equal(shell.picker.getViewModel().selectedKey, 'phone:probeA');
      delayNextSelectB = true;
      const slowBPromise = shell.picker.selectTarget('phone:probeB');
      await new Promise((r) => setTimeout(r, 15));
      assert.equal(shell.picker.getViewModel().pendingSelectKey, 'phone:probeB', 'UX-01: pendingSelectKey must be visible during in-flight switch');
      const fastARes = await shell.picker.selectTarget('phone:probeA');
      assert.equal(fastARes.ok, true);
      releaseSlowSelectB?.();
      const slowBRes = await slowBPromise;
      assert.equal(slowBRes.stale, true, 'UX-01: stale slow B resolution must be discarded as stale');
      assert.equal(shell.picker.getViewModel().selectedKey, 'phone:probeA');
      assert.equal(shell.session.getState().targetKey, 'phone:probeA');
      assert.equal(streamTarget, 'phone:probeA');
      assert.equal(shell.picker.getViewModel().pendingSelectKey, null);

      shell.dispose();
    } finally {
      globalThis.document = prevDoc;
      globalThis.window = prevWin;
    }
  }

  // Part 2: UX-03 first `state` call fails at boot -> Retry recovers AND opens live stream (opens === 1)
  {
    const { rootEl, byId, makeFakeEl } = makeDom();
    globalThis.document = {
      documentElement: makeFakeEl('html'),
      createElement: (tag) => makeFakeEl(tag),
      createElementNS: (_ns, tag) => makeFakeEl(tag),
      addEventListener() {},
      removeEventListener() {},
    };
    globalThis.window = { addEventListener() {}, removeEventListener() {} };

    let failFirstState = true;
    let streamOpens = 0;
    const transport = {
      isStandalone: () => false,
      async call(action) {
        if (action === 'state') {
          if (failFirstState) {
            failFirstState = false;
            throw new Error('initial_state_timeout');
          }
          return {
            ok: true,
            capabilities: { emergencyStop: false, lifecycle: true, windowRescue: false },
            snapshot: {
              rev: 1,
              selected: 'phone:probeA',
              emergency_latched: false,
              emergency_epoch: 0,
              records: phoneRecords,
            },
          };
        }
        return { ok: true };
      },
      async openScreenStream(offer) {
        streamOpens += 1;
        return {
          supportsInPlaceBind: true,
          headerFormat: 'dive.screen.v2',
          initialReady: {
            subscriptionId: `sub-recover-${streamOpens}`,
            targetKey: offer.targetId,
            epoch: 1,
            actualCodec: 'png',
            headerFormat: 'dive.screen.v2',
            control: { holder: 'free', kind: 'soft', epoch: 1, policy: { last_actor_wins: true } },
          },
          sendControl() { return { ok: true }; },
          close() {},
        };
      },
    };

    try {
      const shell = mountDivePreviewShell(rootEl, { transport, locale: 'en' });
      await new Promise((r) => setTimeout(r, 30));
      assert.equal(streamOpens, 0, 'Stream cannot open before initial state succeeds');
      assert.equal(byId.get('lostBanner').hidden, false, 'Initial state failure must surface Retry banner');

      // Click Retry -> state succeeds AND stream opens automatically because liveEnabled=true!
      byId.get('lostReconnectBtn').click();
      await new Promise((r) => setTimeout(r, 40));
      assert.equal(streamOpens, 1, 'UX-03: recovering from initial state failure MUST open the live screen stream');
      assert.equal(shell.session.getState().targetKey, 'phone:probeA');
      assert.equal(byId.get('lostBanner').hidden, true);

      shell.dispose();
    } finally {
      globalThis.document = prevDoc;
      globalThis.window = prevWin;
    }
  }

  // Part 3: UX-03 initial state fails -> user pauses Live -> Retry recovers (0 opens) -> user enables Live (1 open) -> Refresh reuses stream (still 1 open)
  {
    const { rootEl, byId, makeFakeEl } = makeDom();
    globalThis.document = {
      documentElement: makeFakeEl('html'),
      createElement: (tag) => makeFakeEl(tag),
      createElementNS: (_ns, tag) => makeFakeEl(tag),
      addEventListener() {},
      removeEventListener() {},
    };
    globalThis.window = { addEventListener() {}, removeEventListener() {} };

    let failFirstState = true;
    let streamOpens = 0;
    const transport = {
      isStandalone: () => false,
      async call(action) {
        if (action === 'state') {
          if (failFirstState) {
            failFirstState = false;
            throw new Error('initial_state_timeout');
          }
          return {
            ok: true,
            capabilities: { emergencyStop: false, lifecycle: true, windowRescue: false },
            snapshot: {
              rev: 1,
              selected: 'phone:probeA',
              emergency_latched: false,
              emergency_epoch: 0,
              records: phoneRecords,
            },
          };
        }
        return { ok: true };
      },
      async openScreenStream(offer) {
        streamOpens += 1;
        return {
          supportsInPlaceBind: true,
          headerFormat: 'dive.screen.v2',
          initialReady: {
            subscriptionId: `sub-pause-resume-${streamOpens}`,
            targetKey: offer.targetId,
            epoch: 1,
            actualCodec: 'png',
            headerFormat: 'dive.screen.v2',
            control: { holder: 'free', kind: 'soft', epoch: 1, policy: { last_actor_wins: true } },
          },
          sendControl() { return { ok: true }; },
          close() {},
        };
      },
    };

    try {
      const shell = mountDivePreviewShell(rootEl, { transport, locale: 'en' });
      await new Promise((r) => setTimeout(r, 30));
      assert.equal(streamOpens, 0);
      assert.equal(byId.get('lostBanner').hidden, false);

      // Pause Live before retrying initial state
      byId.get('liveBtn').click();
      await new Promise((r) => setTimeout(r, 15));

      // Retry state recovers phone:probeA, but MUST stay at 0 opens while paused
      byId.get('lostReconnectBtn').click();
      await new Promise((r) => setTimeout(r, 35));
      assert.equal(shell.picker.getViewModel().selectedKey, 'phone:probeA');
      assert.equal(streamOpens, 0, 'Paused retry must NOT auto-open stream');
      assert.equal(shell.session.getState().targetKey, '');
      assert.equal(shell.session.getState().hasActiveStream, false);
      assert.equal(byId.get('lostBanner').hidden, true);

      // Re-enable Live -> MUST open stream for phone:probeA exactly once
      byId.get('liveBtn').click();
      await new Promise((r) => setTimeout(r, 35));
      assert.equal(streamOpens, 1, 'Enabling Live after paused recovery MUST open stream once');
      assert.equal(shell.session.getState().targetKey, 'phone:probeA');
      assert.equal(shell.session.getState().hasActiveStream, true);

      // Clicking Refresh afterwards MUST reuse the live stream (opens stays 1)
      byId.get('refreshBtn').click();
      await new Promise((r) => setTimeout(r, 35));
      assert.equal(streamOpens, 1, 'Refresh must reuse existing live stream');

      shell.dispose();
    } finally {
      globalThis.document = prevDoc;
      globalThis.window = prevWin;
    }
  }
});
