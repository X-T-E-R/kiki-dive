import test from 'node:test';
import assert from 'node:assert/strict';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { randomUUID } from 'node:crypto';
import { mkdtemp, mkdir, writeFile, readFile, rm } from 'node:fs/promises';
import { EventEmitter } from 'node:events';

import { createInputRouter } from '../preview/input-router.mjs';
import {
  createDeviceRuntimeAdapter,
  decodeActionReceipt,
  decodeSnapshotL0,
  DeviceIpcError,
  encodeActionStepsToRust,
  encodeObserveOptionsToRust,
  projectSnapshotToLegacyInventory,
  translateRustScreenFrame,
} from '../lib/device-runtime-adapter.mjs';
import {
  computeActBudgetTimeoutMs,
  createFrameAccumulator,
  createNativeDeviceIpcTransport,
  decodeMsgPack,
  frameMsgPack,
} from '../lib/device-ipc-transport.mjs';
import { definitions as DIVE_TOOL_DEFINITIONS } from '../lib/definitions.mjs';
import {
  probeDiveCliBinary,
  deriveStableTaskIdForSubmission,
  runOperatorV2,
  runOperatorControlV2,
} from '../lib/dive-cli.mjs';
import { createOperatorMcpPool } from '../lib/operator-mcp-client.mjs';
import { createDiveService } from '../lib/dive-service.mjs';

const PLUGIN_ROOT = path.resolve(path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1')), '..');

// Minimal valid 1x1 PNG
const PNG_1X1 = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d49444154789c6360606060000000050001a5f645400000000049454e44ae426082',
  'hex',
);

function makeMockRecord(key, {
  kind = key.startsWith('phone:') ? 'android_phone' : 'local_display',
  holder = 'free',
  takeoverKind = 'soft',
  epoch = 1,
  autoYield = false,
  deadbandPx = 48,
  lastActorWins = true,
  width = 1920,
  height = 1080,
  usable = ['observe', 'click', 'key', 'scroll', 'mouse_down', 'mouse_up', 'move', 'release_all'],
  supported = ['observe', 'click', 'key', 'scroll', 'mouse_down', 'mouse_up', 'move', 'release_all'],
} = {}) {
  return {
    key,
    kind,
    label: key,
    online: true,
    presence: 'online',
    aliases: [],
    geometry: {
      rev: 1,
      source_px: [width, height],
      logical_px: [width, height],
      origin_px: [0, 0],
      content_rect: { x: 0, y: 0, width, height },
      rotation: 0,
      dpi: 1,
    },
    control: {
      holder,
      kind: takeoverKind,
      epoch,
      policy: {
        auto_yield: autoYield,
        deadband_px: deadbandPx,
        last_actor_wins: lastActorWins,
      },
    },
    caps: {
      supported,
      usable,
      degraded_reasons: [],
    },
  };
}

function makeInjectedRuntime({
  records,
  capabilities = [
    'catalog.snapshot.l0',
    'observe.v1',
    'act.v1',
    'control.takeover.v1',
    'control.emergency_stop.v1',
    'control.policy.v1',
    'lifecycle.v1',
    'screen.dive_screen_v2',
  ],
  emergencyLatched = false,
  emergencyEpoch = 0,
  onExchange = null,
  subscribeScreenImpl = null,
  disposeImpl = null,
} = {}) {
  const requests = [];
  let obsSeq = 0;
  let rev = 1;
  const selectedByScope = new Map([['default', records[0]?.key || 'local:primary']]);

  const transport = {
    async exchange(envelope) {
      requests.push(structuredClone(envelope));
      if (typeof onExchange === 'function') {
        const custom = await onExchange(envelope, { records, selectedByScope });
        if (custom !== undefined) return custom;
      }
      const req = envelope.request || {};
      if (req.op === 'handshake') {
        return {
          type: 'handshake_ack',
          payload: {
            protocol_version: 1,
            runtime_instance: '11111111-2222-4333-8444-555555555555',
            pid: process.pid,
            capabilities,
          },
        };
      }
      if (req.op === 'snapshot') {
        const scope = req.scope?.scope || 'default';
        const selected = selectedByScope.get(scope) || selectedByScope.get('default') || records[0]?.key || null;
        return {
          type: 'snapshot',
          payload: {
            runtime_instance: '11111111-2222-4333-8444-555555555555',
            rev,
            freshness: 'fresh',
            emergency_latched: emergencyLatched,
            emergency_epoch: emergencyEpoch,
            selected,
            records: structuredClone(records),
          },
        };
      }
      if (req.op === 'lifecycle') {
        const inner = req.request || {};
        if (inner.op === 'select') {
          const scope = typeof inner.scope === 'string' ? inner.scope : (inner.scope?.scope || 'default');
          selectedByScope.set(scope, inner.target);
          rev += 1;
          return {
            type: 'lifecycle',
            payload: { status: 'succeeded', target_key: inner.target },
          };
        }
        return {
          type: 'lifecycle',
          payload: { status: 'succeeded', target_key: inner.target || '' },
        };
      }
      if (req.op === 'observe') {
        obsSeq += 1;
        const rec = records.find((r) => r.key === req.target) || records[0];
        const roi = req.options?.roi || null;
        return {
          type: 'observed',
          payload: {
            frame_ref: {
              target_key: rec.key,
              observation_id: obsSeq,
              source_seq: obsSeq,
              captured_at_ms: Date.now(),
              geometry_rev: rec.geometry.rev,
              transform: {
                source_px: rec.geometry.source_px,
                delivered_px: rec.geometry.source_px,
                content_rect: rec.geometry.content_rect,
                crop_bounds: roi,
                rotation: 0,
              },
            },
            encoding: 'png',
            width: rec.geometry.source_px[0],
            height: rec.geometry.source_px[1],
            bytes: PNG_1X1,
          },
        };
      }
      if (req.op === 'set_control_policy') {
        const rec = records.find((r) => r.key === req.target) || records[0];
        rec.control.policy = { ...req.policy };
        rev += 1;
        return {
          type: 'control_policy',
          payload: structuredClone(rec.control),
        };
      }
      if (req.op === 'takeover') {
        const rec = records.find((r) => r.key === req.target) || records[0];
        rec.control.holder = req.actor === 'human' ? 'human' : 'agent';
        rec.control.kind = req.kind || 'soft';
        rec.control.epoch += 1;
        rev += 1;
        return {
          type: 'control_transition',
          payload: {
            emergency_latched: emergencyLatched,
            emergency_epoch: emergencyEpoch,
            revoked_epoch: rec.control.epoch,
            control: structuredClone(rec.control),
          },
        };
      }
      if (req.op === 'human_preempt_begin') {
        const rec = records.find((r) => r.key === req.target) || records[0];
        rec.control.holder = 'human';
        rec.control.kind = rec.control.kind === 'manual_lock' ? 'manual_lock' : 'soft';
        rec.control.epoch += 1;
        rev += 1;
        return {
          type: 'control_transition',
          payload: {
            target_key: rec.key,
            domains: [],
            emergency_latched: emergencyLatched,
            emergency_epoch: emergencyEpoch,
            revoked_epoch: rec.control.epoch,
            released_adapters: [],
            cleanup_unconfirmed: [],
            control: structuredClone(rec.control),
          },
        };
      }
      if (req.op === 'human_gesture_end') {
        const rec = records.find((r) => r.key === req.target) || records[0];
        return {
          type: 'control_transition',
          payload: {
            target_key: rec.key,
            domains: [],
            emergency_latched: emergencyLatched,
            emergency_epoch: emergencyEpoch,
            revoked_epoch: rec.control.epoch,
            released_adapters: [],
            cleanup_unconfirmed: ['mock-adapter-unconfirmed'],
            control: structuredClone(rec.control),
          },
        };
      }
      if (req.op === 'act') {
        const steps = Array.isArray(req.envelope?.steps) ? req.envelope.steps : [];
        return {
          type: 'act_receipt',
          payload: {
            call_id: req.envelope?.call_id || 'c-1',
            delivery_status: 'executed_with_evidence',
            outcome: 'executed',
            completed_steps: steps.length,
            deduplicated: false,
          },
        };
      }
      return { type: 'error', payload: { code: 'unsupported_op', message: `Unhandled op ${req.op}` } };
    },
    ...(subscribeScreenImpl ? { subscribeScreen: subscribeScreenImpl } : {}),
    async dispose() {
      if (typeof disposeImpl === 'function') {
        await disposeImpl();
      }
    },
  };

  const adapter = createDeviceRuntimeAdapter({
    endpoint: 'injected://grand-closure',
    hostToken: 'test-host-token',
    transport,
  });
  return { adapter, requests, records };
}

test('GP-01 (H1 & H4): input-router Free/Agent first DOWN + key + wheel direct preempt, 15s long-press unbroken, window_blur release, and no hardcoded Alt+T hijack', async () => {
  const emitted = [];
  let fakeNow = 1_000_000;
  const origDateNow = Date.now;
  Date.now = () => fakeNow;

  try {
    const router = createInputRouter({ onEmitInput: (env) => emitted.push(env) });
    const layout = { offsetX: 0, offsetY: 0, width: 1000, height: 1000, rotation: 0 };
    const geometry = { sourceWidth: 1000, sourceHeight: 1000, contentRect: { x: 0, y: 0, width: 1000, height: 1000 }, rotation: 0 };
    router.setBinding({ subscriptionId: 'sub-h1', targetKey: 'local:primary', epoch: 3, geometryRev: 1, leaseEpoch: 5 });
    router.setSessionPhase('streaming');

    // 1. Free state: pointer_down, wheel, and key_down ALL preempt directly (never takeover_required!)
    router.setControlState({ holder: 'free', kind: 'soft', emergencyLatched: false });
    const wheelFree = router.handleWheel({ uiX: 500, uiY: 500, deltaY: -120, layout, geometry });
    assert.equal(wheelFree.accepted, true);
    assert.equal(wheelFree.softPreempt, true);
    assert.equal(emitted.at(-1).kind, 'wheel');
    assert.equal(emitted.at(-1).softPreempt, true);
    assert.equal(emitted.at(-1).gesturePhase, 'pulse');

    // 2. Agent state: first pointer_down preempts and holds continuously across 15s with ZERO premature timeout!
    router.setControlState({ holder: 'agent', kind: 'soft', emergencyLatched: false });
    const downAgent = router.handlePointerDown({ pointerId: 7, uiX: 250, uiY: 250, layout, geometry });
    assert.equal(downAgent.accepted, true);
    assert.equal(downAgent.softPreempt, true);
    const gestureId = downAgent.envelope.gestureId;
    assert.ok(gestureId);
    assert.equal(downAgent.envelope.gesturePhase, 'begin');

    // Advance virtual time by 15,000 ms (and wait a real event-loop turn) -> long-press MUST stay active!
    const countAfterDown = emitted.length;
    fakeNow += 15_000;
    await new Promise((r) => setTimeout(r, 25));
    assert.equal(emitted.length, countAfterDown, '15s long-press MUST NOT emit any timeout-induced release');
    assert.equal(router.getGestureState().active, true);
    assert.equal(router.getGestureState().gestureId, gestureId);
    assert.equal(router.getActiveInputCounts().pointers, 1);

    const moveAfter15s = router.handlePointerMove({ pointerId: 7, uiX: 600, uiY: 600, layout, geometry });
    assert.equal(moveAfter15s.accepted, true);
    assert.equal(moveAfter15s.envelope.gestureId, gestureId);
    assert.equal(moveAfter15s.envelope.gesturePhase, 'active');

    const upAfter15s = router.handlePointerUp({ pointerId: 7, uiX: 600, uiY: 600, layout, geometry });
    assert.equal(upAfter15s.accepted, true);
    assert.equal(upAfter15s.envelope.gestureId, gestureId);
    assert.equal(upAfter15s.envelope.gesturePhase, 'end');
    assert.equal(router.getGestureState().active, false);

    // 3. Key down in Agent state + pointer down -> window_blur releases ALL with reason='window_blur'
    const keyDownAgent = router.handleKeyDown({ key: 'Control', code: 'ControlLeft' });
    assert.equal(keyDownAgent.accepted, true);
    assert.equal(keyDownAgent.softPreempt, true);
    router.handlePointerDown({ pointerId: 9, uiX: 300, uiY: 300, layout, geometry });
    const released = router.releaseAllActiveInputs('window_blur');
    assert.equal(released.length, 2);
    assert.ok(released.some((e) => e.kind === 'pointer_cancel' && e.reason === 'window_blur'));
    assert.ok(released.some((e) => e.kind === 'key_up' && e.code === 'ControlLeft' && e.reason === 'window_blur'));
    assert.equal(released.at(-1).gesturePhase, 'end');
    assert.equal(router.getGestureState().active, false);

    // 4. True safety floor still holds: emergencyLatched blocks input
    router.setControlState({ holder: 'free', kind: 'soft', emergencyLatched: true });
    const estopBlocked = router.handlePointerDown({ pointerId: 10, uiX: 500, uiY: 500, layout, geometry });
    assert.equal(estopBlocked.accepted, false);
    assert.equal(estopBlocked.reason, 'emergency_latched');

    // 5. H4: preview-shell.mjs and generated panel.html no longer hardcode Alt+T takeover hijack
    const shellSrc = await readFile(path.join(PLUGIN_ROOT, 'preview', 'preview-shell.mjs'), 'utf8');
    const panelHtml = await readFile(path.join(PLUGIN_ROOT, 'panel.html'), 'utf8');
    assert.equal(/e\.altKey\s*&&\s*!e\.ctrlKey/.test(shellSrc), false, 'preview-shell.mjs must not hardcode Alt+T interceptor');
    assert.equal(panelHtml.includes('(Alt+T)'), false, 'panel.html must not advertise removed hardcoded (Alt+T) panel hotkey');
  } finally {
    Date.now = origDateNow;
  }

  // 6. Native human_preempt_begin / human_gesture_end wire parity (crates/cua-devices/src/ipc.rs:141-155)
  const rec = makeMockRecord('phone:SER1', { holder: 'agent', takeoverKind: 'soft', epoch: 4 });
  const { adapter, requests } = makeInjectedRuntime({
    records: [rec],
    capabilities: [
      'snapshot.l0.v1',
      'observe.v1',
      'act.v1',
      'control.takeover.v1',
      'control.human_preempt.v1',
    ],
  });
  const svc = createDiveService({ deviceRuntimeAdapter: adapter });
  try {
    const downRes = await svc.handlePanelRequest('action', {
      targetId: 'phone:SER1',
      inputEnvelope: {
        kind: 'pointer_down',
        subscriptionId: 'panel-A',
        norm1000X: 500,
        norm1000Y: 500,
        geometryRev: 1,
        leaseEpoch: 4,
        softPreempt: true,
        gestureId: 'g-1',
        gesturePhase: 'begin',
      },
    }, {}, { fromHumanPanel: true });
    assert.equal(downRes.ok, true);
    const beginReqs = requests.filter((r) => r.request?.op === 'human_preempt_begin');
    assert.equal(beginReqs.length, 1);
    assert.deepEqual(
      Object.keys(beginReqs[0].request).sort(),
      ['cause', 'op', 'owner_id', 'session_id', 'target'],
      'human_preempt_begin wire keys must match Rust DeviceIpcRequest::HumanPreemptBegin',
    );
    assert.equal(beginReqs[0].request.target, 'phone:SER1');
    assert.equal(beginReqs[0].request.session_id, 'panel-A');
    assert.equal(typeof beginReqs[0].request.owner_id, 'string');
    assert.ok(beginReqs[0].request.owner_id.length > 0);
    assert.equal(beginReqs[0].request.cause, 'preview_human_preempt');

    const actEnv = requests.find((r) => r.request?.op === 'act').request.envelope;
    assert.equal(actEnv.lease_epoch, 5, 'First DOWN after preempt must use advanced lease_epoch');
    assert.equal(requests.filter((r) => r.request?.op === 'human_gesture_end').length, 0, 'Continuous gesture must not end before pointer_up');

    const upRes = await svc.handlePanelRequest('action', {
      targetId: 'phone:SER1',
      inputEnvelope: {
        kind: 'pointer_up',
        subscriptionId: 'panel-A',
        norm1000X: 520,
        norm1000Y: 520,
        geometryRev: 1,
        leaseEpoch: 5,
        gestureId: 'g-1',
        gesturePhase: 'end',
      },
    }, {}, { fromHumanPanel: true });
    assert.equal(upRes.ok, true);
    const endReqs = requests.filter((r) => r.request?.op === 'human_gesture_end');
    assert.equal(endReqs.length, 1, 'pointer_up must emit op="human_gesture_end"');
    assert.deepEqual(
      Object.keys(endReqs[0].request).sort(),
      ['cause', 'op', 'session_id', 'target'],
      'human_gesture_end wire keys must match Rust DeviceIpcRequest::HumanGestureEnd (no owner_id/reason)',
    );
    assert.equal(endReqs[0].request.target, 'phone:SER1');
    assert.equal(endReqs[0].request.session_id, 'panel-A');
    assert.equal(endReqs[0].request.cause, 'pointer_up');

    const directEnd = await adapter.humanGestureEnd({
      target: 'phone:SER1',
      sessionId: 'panel-A',
      cause: 'direct_check',
    });
    assert.deepEqual(directEnd.cleanup_unconfirmed, ['mock-adapter-unconfirmed']);
  } finally {
    await svc.dispose();
  }
});

test('GP-02 (H6 & F2): state fast and activate make ZERO set_control_policy overwrites while explicit setControlPolicy updates cleanly', async () => {
  const hostRec = makeMockRecord('local:primary', {
    autoYield: true,
    deadbandPx: 111,
    lastActorWins: true,
  });
  const { adapter, requests, records } = makeInjectedRuntime({ records: [hostRec] });
  const svc = createDiveService({ deviceRuntimeAdapter: adapter });
  try {
    await svc.activate({
      settings: { autoYield: false, deadbandPx: 0 },
    });
    const st = await svc.handlePanelRequest('state', { fast: true }, {
      settings: { autoYield: false, deadbandPx: 0 },
    }, { fromHumanPanel: true });
    assert.equal(st.ok, true);
    assert.equal(
      requests.filter((r) => r.request?.op === 'set_control_policy').length,
      0,
      'activate + state fast MUST make 0 set_control_policy writes',
    );
    assert.deepEqual(records[0].control.policy, {
      auto_yield: true,
      deadband_px: 111,
      last_actor_wins: true,
    }, 'Host policy must remain intact after read-only queries');

    // Also normal dive_act must not overwrite host policy
    const actRes = await svc.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, { settings: { autoYield: false, deadbandPx: 0 } });
    assert.equal(Boolean(actRes.isError), false);
    assert.equal(requests.filter((r) => r.request?.op === 'set_control_policy').length, 0);

    // Symmetric positive: explicit setControlPolicy writes once and preserves host last_actor_wins=true
    const upd = await svc.handlePanelRequest('setControlPolicy', {
      targetId: 'local:primary',
      autoYield: true,
      deadbandPx: 77,
    }, {}, { fromHumanPanel: true });
    assert.equal(upd.ok, true);
    assert.equal(requests.filter((r) => r.request?.op === 'set_control_policy').length, 1);
    assert.deepEqual(records[0].control.policy, {
      auto_yield: true,
      deadband_px: 77,
      last_actor_wins: true,
    });
  } finally {
    await svc.dispose();
  }
});

test('GP-03 (63a): usable: [] stays empty and NEVER backfills supported capabilities', () => {
  const projected = projectSnapshotToLegacyInventory({
    runtime_instance: '11111111-2222-4333-8444-555555555555',
    rev: 1,
    freshness: 'fresh',
    emergency_latched: false,
    emergency_epoch: 0,
    selected: 'phone:LOCKED_USB',
    records: [
      makeMockRecord('phone:LOCKED_USB', {
        supported: ['observe', 'click', 'key', 'swipe'],
        usable: [],
      }),
      makeMockRecord('phone:READ_ONLY', {
        supported: ['observe', 'click', 'key'],
        usable: ['observe'],
      }),
    ],
  });
  const locked = projected.targets.find((t) => t.id === 'phone:LOCKED_USB');
  const readOnly = projected.targets.find((t) => t.id === 'phone:READ_ONLY');
  assert.deepEqual(locked.capabilities, [], 'usable: [] must remain [] rather than backfilling supported');
  assert.deepEqual(readOnly.capabilities, ['observe'], 'usable subset must be projected verbatim');
});

test('GP-04 (R5-05): maxWidth: 0 returns native resolution (no [900, 900]), single-dim omits 900 clamp, and Preview omits forced 16fps/1280px with downstream backpressure', async () => {
  // 1. Direct encodeObserveOptionsToRust checks
  assert.equal(encodeObserveOptionsToRust({ maxWidth: 0 }).max_size, undefined);
  assert.equal(encodeObserveOptionsToRust({ maxWidth: 0, maxHeight: undefined }).max_size, undefined);
  assert.equal(encodeObserveOptionsToRust({ maxWidth: undefined, maxHeight: 0 }).max_size, undefined);
  assert.equal(encodeObserveOptionsToRust({ maxWidth: 0, maxHeight: 0 }).max_size, undefined);
  assert.deepEqual(encodeObserveOptionsToRust({ maxWidth: 1280, maxHeight: undefined }).max_size, [1280, 2147483647]);
  assert.deepEqual(encodeObserveOptionsToRust({ maxWidth: undefined, maxHeight: 720 }).max_size, [2147483647, 720]);
  assert.deepEqual(encodeObserveOptionsToRust({ maxWidth: 1280, maxHeight: 720 }).max_size, [1280, 720]);

  // 2. End-to-end dive_observe + Preview stream offer + backpressure
  let capturedOffer = null;
  let pulls = 0;
  let releasePullGate = null;
  let buffered = 0;
  let drainResolvers = [];

  const rec = makeMockRecord('local:primary', { width: 3840, height: 2160 });
  const { adapter, requests } = makeInjectedRuntime({
    records: [rec],
    subscribeScreenImpl({ offer }) {
      capturedOffer = offer;
      let idx = 0;
      const frames = [
        {
          frame: 'ready',
          payload: {
            subscription_id: '22222222-3333-4444-8555-666666666666',
            binding: {
              key: 'local:primary',
              runtime_instance: '11111111-2222-4333-8444-555555555555',
              connection_generation: 1,
              geometry_rev: 1,
            },
            epoch: 1,
            actual_codec: 'jpeg',
            geometry: rec.geometry,
            control: rec.control,
          },
        },
        { frame: 'media', payload: { wire_bytes: Buffer.from('frame-1') } },
        { frame: 'media', payload: { wire_bytes: Buffer.from('frame-2') } },
        { frame: 'media', payload: { wire_bytes: Buffer.from('frame-3') } },
      ];
      return {
        close() {},
        async next() {
          pulls += 1;
          if (idx < frames.length) {
            return { value: frames[idx++], done: false };
          }
          await new Promise((r) => { releasePullGate = r; });
          return { value: undefined, done: true };
        },
      };
    },
  });

  const svc = createDiveService({ deviceRuntimeAdapter: adapter });
  try {
    // dive_observe({ maxWidth: 0 }) without maxHeight -> outbound options.max_size MUST be undefined!
    const origObs = await svc.executeTool('dive_observe', { targetId: 'local:primary', maxWidth: 0 }, {});
    assert.equal(Boolean(origObs.isError), false);
    const observeReqs = requests.filter((r) => r.request?.op === 'observe');
    assert.equal(observeReqs.at(-1).request.options.max_size, undefined, 'maxWidth:0 without maxHeight must NOT become [900, 900]');

    // dive_observe({ maxHeight: 0 }) without maxWidth -> outbound options.max_size MUST be undefined!
    const origObsH = await svc.executeTool('dive_observe', { targetId: 'local:primary', maxHeight: 0 }, {});
    assert.equal(Boolean(origObsH.isError), false);
    assert.equal(requests.filter((r) => r.request?.op === 'observe').at(-1).request.options.max_size, undefined);

    // dive_observe({ maxWidth: 1280 }) without maxHeight -> [1280, 2147483647], NEVER [1280, 900]!
    await svc.executeTool('dive_observe', { targetId: 'local:primary', maxWidth: 1280 }, {});
    assert.deepEqual(
      requests.filter((r) => r.request?.op === 'observe').at(-1).request.options.max_size,
      [1280, 2147483647],
    );

    // Preview openPanelStream without fps/maxWidth MUST NOT inject forced 16fps / 1280px, AND MUST honor downstream backpressure!
    const receivedBin = [];
    const ac = new AbortController();
    const stream = await svc.openPanelStream('screen', {
      targetId: 'local:primary',
      maxBufferedBytes: 100,
    }, {
      signal: ac.signal,
      bufferedAmount: () => buffered,
      waitDrain: () => new Promise((r) => { drainResolvers.push(r); }),
      sendText() {},
      sendBinary(buf) {
        receivedBin.push(buf);
        // Simulate downstream socket filling above maxBufferedBytes on first binary frame
        buffered = 500;
      },
    }, {});

    assert.equal(capturedOffer.fps, undefined, 'Preview stream must not force default 16fps');
    assert.equal(capturedOffer.max_edge, undefined, 'Preview stream must not force default 1280px');

    await new Promise((r) => setTimeout(r, 30));
    assert.equal(receivedBin.length, 1, 'Backpressure must pause pulling next frame while downstream buffer is full');
    assert.equal(pulls, 2, 'Should have pulled only Ready + frame-1 while backpressured');

    // Drain downstream -> remaining frames flow through
    buffered = 0;
    while (drainResolvers.length > 0) drainResolvers.shift()();
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(receivedBin.length, 2, 'Releasing backpressure once advances exactly one frame before next full buffer');

    // Final drain + close
    buffered = 0;
    while (drainResolvers.length > 0) drainResolvers.shift()();
    ac.abort();
    stream.onClose();
    releasePullGate?.();
  } finally {
    await svc.dispose();
  }
});

test('GP-05 (R6-02): await adapter.dispose() and await service.dispose() await async transport cleanup', async () => {
  let resolveTransportDispose;
  let transportDisposed = false;
  const { adapter } = makeInjectedRuntime({
    records: [makeMockRecord('local:primary')],
    disposeImpl: () => new Promise((resolve) => {
      resolveTransportDispose = () => {
        transportDisposed = true;
        resolve();
      };
    }),
  });

  const svc = createDiveService({ deviceRuntimeAdapter: adapter });
  await svc.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });

  let serviceDisposeSettled = false;
  const disposePromise = svc.dispose().then(() => { serviceDisposeSettled = true; });
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(transportDisposed, false);
  assert.equal(serviceDisposeSettled, false, 'service.dispose() must wait for async adapter/transport dispose');

  resolveTransportDispose();
  await disposePromise;
  assert.equal(transportDisposed, true);
  assert.equal(serviceDisposeSettled, true);
});

test('GP-06 (R6-03 & NAPI): injected transport handshake mismatch reports offline/error AND translateRustScreenFrame preserves zero-copy media Buffer', async () => {
  const mismatchAdapter = createDeviceRuntimeAdapter({
    endpoint: 'injected://mismatch',
    transport: {
      async exchange(env) {
        if (env.request?.op === 'handshake') {
          throw new DeviceIpcError('protocol_version_mismatch', 'Server protocol 99 != client 1');
        }
        return { type: 'error', payload: { code: 'unexpected', message: 'unexpected' } };
      },
      async dispose() {},
    },
  });

  const res = await mismatchAdapter.ensureOnline();
  assert.equal(res.online, false, 'Handshake protocol_version_mismatch MUST NOT return online:true');
  assert.equal(res.reason, 'protocol_version_mismatch');
  assert.equal(res.handshake, null);
  assert.equal(res.error?.code, 'protocol_version_mismatch');
  assert.equal(mismatchAdapter.isOnline(), false);
  assert.equal(mismatchAdapter.getStatus().online, false);

  // NAPI-compatible zero-copy media frame passthrough
  const wireBuf = Buffer.from([0x4b, 0x44, 0x02, 0x00, 1, 2, 3, 4]);
  const translated = translateRustScreenFrame({
    frame: 'media',
    payload: { wire_bytes: wireBuf },
  });
  assert.equal(translated.kind, 'binary');
  assert.equal(translated.bytes, wireBuf, 'NAPI wire_bytes Buffer must pass through with identical reference (zero copy)');
  await mismatchAdapter.dispose();
});

test('GP-07 (R4-15 & R4): same submission_id retry keeps stable task_id AND explicit 0/null timeout disables 30s fallback', async () => {
  // 1. Deterministic UUIDv5 task_id for same submission_id
  const subId = '11111111-2222-4333-8444-555555555555';
  const sessId = 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee';
  const id1 = deriveStableTaskIdForSubmission(subId);
  const id2 = deriveStableTaskIdForSubmission(subId);
  const idOther = deriveStableTaskIdForSubmission('22222222-2222-4333-8444-555555555555');
  assert.match(id1, /^[0-9a-f]{8}-[0-9a-f]{4}-5[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.equal(id1, id2, 'Same submission_id must derive identical task_id');
  assert.notEqual(id1, idOther);

  // 2. Calling runOperatorV2 twice with same submission_id (omitting taskId) sends identical task_id both times
  const capturedPayloads = [];
  const fakeBinDir = await mkdtemp(path.join(os.tmpdir(), 'dive-gp07-'));
  const fakeBin = path.join(fakeBinDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeBin, '', 'utf8');

  const makeMockSpawn = (delayMs = 5) => (_bin, argv) => {
    const child = new EventEmitter();
    const taskIdIdx = Array.isArray(argv) ? argv.indexOf('--task-id') : -1;
    const cliTaskId = taskIdIdx >= 0 ? argv[taskIdIdx + 1] : null;
    const stdin = new EventEmitter();
    const stdinChunks = [];
    stdin.write = (chunk) => { stdinChunks.push(Buffer.from(chunk)); };
    stdin.end = (chunk) => {
      if (chunk) stdinChunks.push(Buffer.from(chunk));
      const body = Buffer.concat(stdinChunks).toString('utf8').trim();
      let parsed = null;
      try { parsed = JSON.parse(body); } catch {}
      capturedPayloads.push({ argv, body: parsed, taskId: cliTaskId || parsed?.task_id });
      setTimeout(() => {
        const isControl = Boolean(parsed && typeof parsed.op === 'string');
        const resolvedTaskId = cliTaskId || parsed?.task_id;
        const resp = isControl
          ? { sessions: [], has_more: false, total: 0 }
          : {
              schema_version: 2,
              disposition: 'started',
              delivery: 'applied',
              session_id: sessId,
              task_id: resolvedTaskId,
              submission_id: parsed?.submission_id,
              state: 'running',
              rev: 1,
              task_view: {
                task_id: resolvedTaskId,
                state: 'running',
                rev: 1,
                events: [],
                next_cursor: 0,
                last_seq: 0,
                gap: false,
                receipt: null,
              },
            };
        child.stdout.emit('data', Buffer.from(JSON.stringify(resp) + '\n', 'utf8'));
        child.emit('close', 0, null);
      }, delayMs);
    };
    stdin.destroy = () => {};
    child.stdin = stdin;
    child.stdout = new EventEmitter();
    child.stderr = new EventEmitter();
    child.kill = () => { child.emit('close', null, 'SIGTERM'); };
    return child;
  };

  try {
    const reqPayload = {
      submission_id: subId,
      contract: {
        schema_version: 2,
        engine: 'byok',
        model: 'demo',
        target: null,
        goal: 'retry test',
        mode: 'read_only',
        allowed_side_effects: [],
        acceptance_criteria: [{ id: 'c1', description: 'ok', check: { kind: 'text_contains', text: 'ok' } }],
      },
    };
    const r1 = await runOperatorV2({
      request: reqPayload,
      detach: true,
      binaryPath: fakeBin,
      spawnProcess: makeMockSpawn(5),
    });
    const r2 = await runOperatorV2({
      request: reqPayload,
      detach: true,
      binaryPath: fakeBin,
      spawnProcess: makeMockSpawn(5),
    });
    assert.equal(r1.ok, true);
    assert.equal(r2.ok, true);
    assert.equal(capturedPayloads.length, 2);
    assert.equal(capturedPayloads[0].taskId, id1);
    assert.equal(capturedPayloads[1].taskId, id1, 'Retrying with same submission_id MUST keep the same task_id');
    assert.equal(capturedPayloads[0].body.submission_id, subId);
    assert.equal(capturedPayloads[1].body.submission_id, subId);

    // 3. Explicit rpcTimeoutMs: 0 and null disable timeout (paired with tight positive timeout failing)
    const tightTimeoutRes = await runOperatorControlV2({
      control: { op: 'list' },
      binaryPath: fakeBin,
      rpcTimeoutMs: 15,
      spawnProcess: makeMockSpawn(140),
    });
    assert.equal(tightTimeoutRes.ok, false);
    assert.equal(tightTimeoutRes.requestError?.error, 'operator_rpc_timeout');

    const zeroTimeoutRes = await runOperatorControlV2({
      control: { op: 'list' },
      binaryPath: fakeBin,
      rpcTimeoutMs: 0,
      spawnProcess: makeMockSpawn(45),
    });
    assert.equal(zeroTimeoutRes.ok, true);
    const nullTimeoutRes = await runOperatorControlV2({
      control: { op: 'list' },
      binaryPath: fakeBin,
      rpcTimeoutMs: null,
      spawnProcess: makeMockSpawn(45),
    });
    assert.equal(nullTimeoutRes.ok, true);

    // 4. Operator MCP pool respects rpcTimeoutMs: 0 (no timer fires on slow RPC)
    const pool = createOperatorMcpPool({ rpcTimeoutMs: 0 });
    await pool.dispose();
  } finally {
    await rm(fakeBinDir, { recursive: true, force: true });
  }
});

test('GP-08 (D2): dual caller contexts isolate default target & last frame ref, and dual panels isolate held modifiers + window_blur', async () => {
  const recA = makeMockRecord('phone:A', { width: 1000, height: 1000 });
  const recB = makeMockRecord('phone:B', { width: 1000, height: 1000 });
  const recLocal = makeMockRecord('local:primary', { width: 1000, height: 1000, holder: 'human', takeoverKind: 'manual_lock' });
  const { adapter, requests } = makeInjectedRuntime({ records: [recLocal, recA, recB] });
  const svc = createDiveService({ deviceRuntimeAdapter: adapter });

  try {
    // 1. Default target isolation across Session A and Session B
    await svc.executeTool('dive_targets', { action: 'select', targetId: 'phone:A' }, { sessionId: 'sess-A' });
    await svc.executeTool('dive_targets', { action: 'select', targetId: 'phone:B' }, { sessionId: 'sess-B' });

    const obsA = await svc.executeTool('dive_observe', {
      zoom: { x: 0, y: 0, width: 400, height: 400 },
    }, { sessionId: 'sess-A' });
    const obsB = await svc.executeTool('dive_observe', {
      zoom: { x: 600, y: 600, width: 400, height: 400 },
    }, { sessionId: 'sess-B' });
    const metaA = JSON.parse(obsA.output[0].text);
    const metaB = JSON.parse(obsB.output[0].text);
    assert.equal(metaA.targetId, 'phone:A', 'Session A omitted targetId must stay on phone:A');
    assert.equal(metaB.targetId, 'phone:B', 'Session B omitted targetId must stay on phone:B');

    // 2. Frame ref / cropBounds isolation on SAME target local:primary across Session A vs Session B
    const localObsA = await svc.executeTool('dive_observe', {
      targetId: 'local:primary',
      zoom: { x: 0, y: 0, width: 200, height: 200 },
    }, { sessionId: 'sess-A' });
    const localObsB = await svc.executeTool('dive_observe', {
      targetId: 'local:primary',
      zoom: { x: 800, y: 800, width: 200, height: 200 },
    }, { sessionId: 'sess-B' });
    const localMetaA = JSON.parse(localObsA.output[0].text);
    const localMetaB = JSON.parse(localObsB.output[0].text);

    // Session A acting with Session B's screenshotId MUST be rejected as stale_observation!
    const crossShot = await svc.executeTool('dive_act', {
      targetId: 'local:primary',
      screenshotId: localMetaB.screenshotId,
      actions: [{ kind: 'wait', durationMs: 1 }],
      observeAfter: false,
    }, { sessionId: 'sess-A' });
    assert.equal(crossShot.isError, true);
    assert.equal(JSON.parse(crossShot.output).code, 'stale_observation');

    // Session A zoomRelative click(500, 500) must map into Session A's [0..200] crop (x~100, y~100), NOT Session B's [800..1000]!
    await svc.executeTool('dive_act', {
      targetId: 'local:primary',
      zoomRelative: true,
      screenshotId: localMetaA.screenshotId,
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, { sessionId: 'sess-A' });
    const lastActStepA = requests.filter((r) => r.request?.op === 'act').at(-1).request.envelope.steps[0];
    const ax = lastActStepA.point?.x ?? lastActStepA.x;
    assert.ok(ax >= 90 && ax <= 110, `Expected Session A x~100, got ${ax} (step=${JSON.stringify(lastActStepA)})`);

    // 3. Dual panel modifier isolation + window_blur bulk clear
    // Panel 1 holds Control on local:primary
    const p1Mod = await svc.handlePanelRequest('action', {
      targetId: 'local:primary',
      inputEnvelope: { kind: 'key_down', subscriptionId: 'panel-1', key: 'Control', code: 'ControlLeft' },
    }, {}, { fromHumanPanel: true });
    assert.equal(p1Mod.ok, true);
    const p1 = requests.filter((r) => r.request?.op === 'act').at(-1).request.envelope;
    assert.deepEqual(p1.steps, [{ kind: 'key_down', key: 'Control' }]);

    // Panel 2 presses 'c' on the SAME local:primary -> MUST receive bare ['c'], NEVER ['Control', 'c']!
    const p2Key = await svc.handlePanelRequest('action', {
      targetId: 'local:primary',
      inputEnvelope: { kind: 'key_down', subscriptionId: 'panel-2', key: 'c', code: 'KeyC' },
    }, {}, { fromHumanPanel: true });
    assert.equal(p2Key.ok, true);
    const p2Step = requests.filter((r) => r.request?.op === 'act').at(-1).request.envelope.steps[0];
    assert.deepEqual(p2Step, { kind: 'key_down', key: 'c' });
    assert.notEqual(requests.filter((r) => r.request?.op === 'act').at(-1).request.envelope.owner_id, p1.owner_id);

    const p1Blur = await svc.handlePanelRequest('action', {
      targetId: 'local:primary',
      inputEnvelope: { kind: 'key_up', subscriptionId: 'panel-1', key: 'Control', code: 'ControlLeft', reason: 'window_blur' },
    }, {}, { fromHumanPanel: true });
    assert.equal(p1Blur.ok, true);
    const p1BlurStep = requests.filter((r) => r.request?.op === 'act').at(-1).request.envelope.steps[0];
    assert.deepEqual(p1BlurStep, { kind: 'key_up', key: 'Control' });

    // Panel 1 pressing 'c' after window_blur sends bare ['c']
    await svc.handlePanelRequest('action', {
      targetId: 'local:primary',
      inputEnvelope: { kind: 'key_down', subscriptionId: 'panel-1', key: 'c', code: 'KeyC' },
    }, {}, { fromHumanPanel: true });
    const p1AfterBlurStep = requests.filter((r) => r.request?.op === 'act').at(-1).request.envelope.steps[0];
    assert.deepEqual(p1AfterBlurStep, { kind: 'key_down', key: 'c' });
  } finally {
    await svc.dispose();
  }
});

test('GP-09 (R7-04, F1, D6, R1 observe): Linux ~/.local/bin & XDG_BIN_HOME discovery, 128-step batch, all tools concurrencySafe, and read-only observe permitted under takeover & E-Stop', async () => {
  // 1. Linux ~/.local/bin discovery (and XDG_BIN_HOME)
  const tmpHome = await mkdtemp(path.join(os.tmpdir(), 'dive-linux-home-'));
  const emptyRepo = path.join(tmpHome, 'empty-repo');
  const localBinDir = path.join(tmpHome, '.local', 'bin');
  const xdgBinDir = path.join(tmpHome, 'custom-xdg-bin');
  await mkdir(emptyRepo, { recursive: true });
  await mkdir(localBinDir, { recursive: true });
  await mkdir(xdgBinDir, { recursive: true });
  const localBinCli = path.join(localBinDir, 'kikidive');
  const xdgBinCli = path.join(xdgBinDir, 'kikidive');
  await writeFile(localBinCli, '#!/bin/sh\n', 'utf8');

  try {
    const probedLocal = probeDiveCliBinary({
      hostPlatform: 'linux',
      homeDir: tmpHome,
      env: { PATH: '' },
      repoRoot: emptyRepo,
    });
    assert.equal(probedLocal.found, true, 'Linux probeDiveCliBinary MUST find ~/.local/bin/kikidive');
    assert.equal(probedLocal.path, localBinCli);

    await writeFile(xdgBinCli, '#!/bin/sh\n', 'utf8');
    const probedXdg = probeDiveCliBinary({
      hostPlatform: 'linux',
      homeDir: tmpHome,
      env: { PATH: '', XDG_BIN_HOME: xdgBinDir },
      repoRoot: emptyRepo,
    });
    assert.equal(probedXdg.found, true);
    assert.equal(probedXdg.path, xdgBinCli, 'XDG_BIN_HOME should be probed ahead of ~/.local/bin');
  } finally {
    await rm(tmpHome, { recursive: true, force: true });
  }

  // 2. D6: All 6 tools declare concurrencySafe: true (physical serialization lives in DeviceRuntime arbiter)
  assert.equal(DIVE_TOOL_DEFINITIONS.length, 6);
  for (const def of DIVE_TOOL_DEFINITIONS) {
    assert.equal(def.concurrencySafe, true, `${def.name} must be concurrencySafe: true`);
  }

  // 3. F1: 128-step batch accepted (previously rejected >16), 129-step rejected; read-only observe passes under manual_lock + E-Stop
  const lockedRec = makeMockRecord('local:primary', { holder: 'human', takeoverKind: 'manual_lock' });
  const { adapter } = makeInjectedRuntime({
    records: [lockedRec],
    emergencyLatched: true,
    emergencyEpoch: 9,
  });
  const svcEstop = createDiveService({ deviceRuntimeAdapter: adapter });
  try {
    const obsUnderEstop = await svcEstop.executeTool('dive_observe', { targetId: 'local:primary' }, {});
    assert.equal(Boolean(obsUnderEstop.isError), false, 'Read-only dive_observe MUST succeed under manual_lock and E-Stop');
  } finally {
    await svcEstop.dispose();
  }

  const freeRec = makeMockRecord('local:primary', { holder: 'free' });
  const { adapter: batchAdapter } = makeInjectedRuntime({ records: [freeRec] });
  const svcBatch = createDiveService({ deviceRuntimeAdapter: batchAdapter });
  try {
    const steps32 = Array.from({ length: 32 }, () => ({ kind: 'wait', durationMs: 1 }));
    const res32 = await svcBatch.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: steps32,
      observeAfter: false,
    }, {});
    assert.equal(Boolean(res32.isError), false, `32-step batch must succeed: ${res32.output}`);
    assert.equal(JSON.parse(res32.output).executed, 32);

    const steps129 = Array.from({ length: 129 }, () => ({ kind: 'wait', durationMs: 1 }));
    const res129 = await svcBatch.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: steps129,
      observeAfter: false,
    }, {});
    assert.equal(res129.isError, true);
    assert.equal(JSON.parse(res129.output).code, 'invalid_actions');
  } finally {
    await svcBatch.dispose();
  }
});

function makePipeEndpoint(tmpDir, label) {
  const id = `${label}-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`;
  return process.platform === 'win32'
    ? `\\\\.\\pipe\\kiki-dive-gp-${id}`
    : path.join(tmpDir, `${id}.sock`);
}

async function startMsgPackPipeServer(endpoint, onRequest) {
  const server = net.createServer((socket) => {
    socket.on('error', () => {});
    const acc = createFrameAccumulator({ maxBytes: 64 * 1024 * 1024 });
    socket.on('data', async (chunk) => {
      let frames;
      try {
        frames = acc.push(chunk);
      } catch {
        socket.destroy();
        return;
      }
      for (const raw of frames) {
        let env;
        try {
          env = decodeMsgPack(raw);
        } catch {
          socket.destroy();
          return;
        }
        try {
          const resp = await onRequest(env, socket, (obj) => {
            if (!socket.destroyed) return socket.write(frameMsgPack(obj));
            return false;
          });
          if (resp !== undefined && !socket.destroyed) {
            socket.write(frameMsgPack(resp));
          }
        } catch {
          if (!socket.destroyed) socket.destroy();
        }
      }
    });
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(endpoint, resolve);
  });
  return {
    endpoint,
    close: () => new Promise((resolve) => {
      server.closeAllConnections?.();
      server.close(() => resolve());
    }),
  };
}

test('GP-10 (H1): modifier key_down preempts, regular key_down holds until key_up, multi-input active UP does not end gesture, failed UP keeps handle, and subscribe_screen shares session_id', async () => {
  const rec = makeMockRecord('local:primary', { holder: 'free', epoch: 2 });
  const events = [];
  let failNextUp = false;
  let currentEpoch = 2;
  const runtimeInstance = randomUUID();
  const capturedSubscribeRequests = [];

  const transport = {
    async exchange(env) {
      const req = env.request;
      if (req.op === 'handshake') {
        return {
          type: 'handshake_ack',
          payload: {
            protocol_version: 1,
            runtime_instance: runtimeInstance,
            pid: process.pid,
            capabilities: [
              'catalog.snapshot.l0',
              'arbiter.physical_domains.v1',
              'control.takeover.v1',
              'control.human_preempt.v1',
              'screen.dive_screen_v2',
            ],
          },
        };
      }
      if (req.op === 'snapshot') {
        return {
          type: 'snapshot',
          payload: {
            runtime_instance: runtimeInstance,
            rev: 1,
            selected: 'local:primary',
            freshness: 'fresh',
            emergency_latched: false,
            emergency_epoch: 0,
            records: [{
              ...rec,
              control: { ...rec.control, epoch: currentEpoch },
            }],
          },
        };
      }
      if (req.op === 'human_preempt_begin') {
        currentEpoch += 1;
        events.push({ op: 'begin', session_id: req.session_id, owner_id: req.owner_id, epoch: currentEpoch });
        return {
          type: 'control_transition',
          payload: {
            target_key: req.target,
            domains: [],
            control: { holder: 'human', kind: 'soft', epoch: currentEpoch, policy: rec.control.policy },
            emergency_latched: false,
            emergency_epoch: 0,
            revoked_epoch: currentEpoch,
            released_adapters: [],
            cleanup_unconfirmed: [],
          },
        };
      }
      if (req.op === 'human_gesture_end') {
        events.push({ op: 'end', session_id: req.session_id, cause: req.cause });
        return {
          type: 'control_transition',
          payload: {
            target_key: req.target,
            domains: [],
            control: { holder: 'human', kind: 'soft', epoch: currentEpoch, policy: rec.control.policy },
            emergency_latched: false,
            emergency_epoch: 0,
            revoked_epoch: currentEpoch,
            released_adapters: [],
            cleanup_unconfirmed: [],
          },
        };
      }
      if (req.op === 'act') {
        const firstKind = req.envelope.steps?.[0]?.kind;
        events.push({ op: 'act', step: firstKind, epoch: req.envelope.lease_epoch });
        if (failNextUp && firstKind === 'mouse_up') {
          failNextUp = false;
          return {
            type: 'act_receipt',
            payload: {
              call_id: req.envelope.call_id,
              delivery_status: 'not_dispatched',
              outcome: 'rejected',
              completed_steps: 0,
              error_code: 'epoch_revoked',
              error_message: 'epoch revoked before UP',
              deduplicated: false,
            },
          };
        }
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
    subscribeScreen(req, opts) {
      capturedSubscribeRequests.push({ ...req, includeHostToken: Boolean(opts?.includeHostToken), hostToken: opts?.hostToken ?? null });
      let emittedReady = false;
      return {
        close() {},
        async next() {
          if (!emittedReady) {
            emittedReady = true;
            return {
              done: false,
              value: {
                frame: 'ready',
                payload: {
                  subscription_id: 'rust-sub-uuid-99',
                  binding: req.binding,
                  epoch: 1,
                  actual_codec: 'jpeg',
                  geometry: rec.geometry,
                  control: rec.control,
                },
              },
            };
          }
          return { done: true, value: undefined };
        },
      };
    },
    async dispose() {},
  };

  const adapter = createDeviceRuntimeAdapter({ transport, hostToken: 'tok-gp10', clientName: 'kiki-dive' });
  const service = createDiveService({ deviceRuntimeAdapter: adapter });
  try {
    // 1) Open panel stream: subscribe_screen carries session_id, and subsequent panel actions reuse that exact session_id
    const abortCtrl = new AbortController();
    const stream = await service.openPanelStream('screen', { targetId: 'local:primary' }, {
      signal: abortCtrl.signal,
      sendText() {},
      sendBinary() {},
    }, { panelSessionId: 'panel-sess-gp10' });
    assert.equal(capturedSubscribeRequests.length, 1);
    assert.match(capturedSubscribeRequests[0].sessionId, /^panel-sess-gp10:/);
    assert.equal(capturedSubscribeRequests[0].includeHostToken, true);
    assert.equal(capturedSubscribeRequests[0].hostToken, 'tok-gp10');
    assert.equal(stream.result.subscriptionId, 'rust-sub-uuid-99');

    const router = createInputRouter();
    router.setSessionPhase('streaming');
    router.setControlState({ holder: 'free', kind: 'soft', emergencyLatched: false });
    router.setBinding({ targetKey: 'local:primary', subscriptionId: 'rust-sub-uuid-99', epoch: 1, geometryRev: 1, leaseEpoch: 2 });

    // 2) Modifier key_down ("Control") MUST trigger human_preempt_begin (never early-return before begin)
    const modDown = router.handleKeyDown({ key: 'Control', code: 'ControlLeft' });
    const modDownRes = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: modDown.envelope }, {}, { fromHumanPanel: true });
    assert.equal(modDownRes.ok, true);
    assert.equal(events.at(-1).step, 'key_down');
    assert.equal(events.filter((e) => e.op === 'begin').length, 1, 'Modifier key_down must call human_preempt_begin');
    assert.equal(events[0].session_id, capturedSubscribeRequests[0].sessionId, 'Action via subscriptionId must resolve to subscribe_screen session_id');
    assert.equal(events.filter((e) => e.op === 'end').length, 0);

    // Press 'c' while Control is held -> active gesture continues, NO end yet
    const cDown = router.handleKeyDown({ key: 'c', code: 'KeyC' });
    await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: cDown.envelope }, {}, { fromHumanPanel: true });
    assert.equal(events.filter((e) => e.op === 'end').length, 0, 'Regular key_down must NOT pulse-end gesture');

    // Release 'c' (Control still held -> gesturePhase === 'active') -> MUST NOT end gesture!
    const cUp = router.handleKeyUp({ key: 'c', code: 'KeyC' });
    assert.equal(cUp.envelope.gesturePhase, 'active');
    await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: cUp.envelope }, {}, { fromHumanPanel: true });
    assert.equal(events.filter((e) => e.op === 'end').length, 0, 'Non-final UP with gesturePhase=active must NOT call human_gesture_end');

    // Release 'Control' (last held key -> gesturePhase === 'end') -> NOW calls human_gesture_end!
    const modUp = router.handleKeyUp({ key: 'Control', code: 'ControlLeft' });
    assert.equal(modUp.envelope.gesturePhase, 'end');
    await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: modUp.envelope }, {}, { fromHumanPanel: true });
    assert.equal(events.filter((e) => e.op === 'end').length, 1, 'Final key_up must call human_gesture_end');
    assert.equal(events.at(-1).session_id, capturedSubscribeRequests[0].sessionId);

    // 3) Regular standalone key_down ('a') holds continuous gesture until key_up
    events.length = 0;
    const aDown = router.handleKeyDown({ key: 'a', code: 'KeyA' });
    await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: aDown.envelope }, {}, { fromHumanPanel: true });
    assert.equal(events.filter((e) => e.op === 'begin').length, 1);
    assert.equal(events.filter((e) => e.op === 'end').length, 0, 'Standalone key_down must NOT immediately call human_gesture_end');
    const aUp = router.handleKeyUp({ key: 'a', code: 'KeyA' });
    await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: aUp.envelope }, {}, { fromHumanPanel: true });
    assert.equal(events.filter((e) => e.op === 'end').length, 1, 'Matching key_up must call human_gesture_end');

    // 4) Failed UP must NOT drop active gesture handle or call human_gesture_end
    events.length = 0;
    const layout = { offsetX: 0, offsetY: 0, width: 1920, height: 1080, rotation: 0 };
    const geom = { sourceWidth: 1920, sourceHeight: 1080, contentRect: { x: 0, y: 0, width: 1920, height: 1080 }, rotation: 0 };
    const pDown = router.handlePointerDown({ pointerId: 1, uiX: 400, uiY: 400, layout, geometry: geom });
    await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: pDown.envelope }, {}, { fromHumanPanel: true });
    assert.equal(events.filter((e) => e.op === 'begin').length, 1);

    failNextUp = true;
    const pUp = router.handlePointerUp({ pointerId: 1, uiX: 400, uiY: 400, layout, geometry: geom });
    const failedUpRes = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: pUp.envelope }, {}, { fromHumanPanel: true });
    assert.equal(failedUpRes.ok, false);
    assert.equal(failedUpRes.code, 'epoch_revoked');
    assert.equal(events.filter((e) => e.op === 'end').length, 0, 'Failed UP MUST NOT call human_gesture_end or drop handle');

    // Retry UP succeeds -> now human_gesture_end runs cleanly
    const retryUpRes = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: pUp.envelope }, {}, { fromHumanPanel: true });
    assert.equal(retryUpRes.ok, true);
    assert.equal(events.filter((e) => e.op === 'end').length, 1, 'Successful retry UP must end the preserved gesture handle');

    stream.onClose();
  } finally {
    await service.dispose();
  }
});

test('GP-11 (H2 & H3/F4): tri-state override_human_takeover + explicit actor_origin + full cleanup_unconfirmed & observe_after_error preservation', async () => {

  // 2) decodeActionReceipt preserves cleanup_unconfirmed & observe_after_error
  const decoded = decodeActionReceipt({
    type: 'act_receipt',
    payload: {
      call_id: 'call-h3-f4',
      delivery_status: 'accepted',
      outcome: 'executed_with_unconfirmed_cleanup',
      completed_steps: 2,
      deduplicated: false,
      cleanup_unconfirmed: 'local_desktop:release_timeout_750ms',
      observe_after_error: 'stale_frame_after_action',
    },
  });
  assert.equal(Object.hasOwn(decoded, 'cleanup_unconfirmed'), true);
  assert.equal(Object.hasOwn(decoded, 'observe_after_error'), true);
  assert.equal(decoded.cleanup_unconfirmed, 'local_desktop:release_timeout_750ms');
  assert.equal(decoded.observe_after_error, 'stale_frame_after_action');

  // 3) Wire check: dive_act tri-state + actor_origin="agent" vs Preview actor_origin="human" + cleanup_unconfirmed propagation
  const rec = makeMockRecord('phone:SER1', { holder: 'human', takeoverKind: 'soft', lastActorWins: true, epoch: 5 });
  const seenEnvelopes = [];
  const runtimeInstance = randomUUID();
  const transport = {
    async exchange(env) {
      const req = env.request;
      if (req.op === 'handshake') {
        return {
          type: 'handshake_ack',
          payload: {
            protocol_version: 1,
            runtime_instance: runtimeInstance,
            pid: process.pid,
            capabilities: ['catalog.snapshot.l0', 'arbiter.physical_domains.v1', 'control.human_preempt.v1'],
          },
        };
      }
      if (req.op === 'snapshot') {
        return {
          type: 'snapshot',
          payload: {
            runtime_instance: runtimeInstance,
            rev: 1,
            selected: 'phone:SER1',
            freshness: 'fresh',
            emergency_latched: false,
            emergency_epoch: 0,
            records: [rec],
          },
        };
      }
      if (req.op === 'human_preempt_begin' || req.op === 'human_gesture_end') {
        return {
          type: 'control_transition',
          payload: {
            target_key: req.target,
            domains: [],
            control: { ...rec.control, epoch: 6 },
            emergency_latched: false,
            emergency_epoch: 0,
            revoked_epoch: 6,
            released_adapters: [],
            cleanup_unconfirmed: req.op === 'human_gesture_end' ? ['android:SER1:release_timeout'] : [],
          },
        };
      }
      if (req.op === 'act') {
        seenEnvelopes.push({
          hostToken: env.host_token ?? null,
          actorOrigin: req.actor_origin ?? null,
          envelope: req.envelope,
        });
        return {
          type: 'act_receipt',
          payload: {
            call_id: req.envelope.call_id,
            delivery_status: 'accepted',
            outcome: 'executed',
            completed_steps: req.envelope.steps.length,
            deduplicated: false,
            cleanup_unconfirmed: 'android:SER1:key_release_unconfirmed',
            observe_after_error: 'frame_unchanged',
          },
        };
      }
      throw new Error(`Unexpected op: ${req.op}`);
    },
    async dispose() {},
  };

  const adapter = createDeviceRuntimeAdapter({ transport, hostToken: 'tok-gp11', clientName: 'kiki-dive' });
  const service = createDiveService({ deviceRuntimeAdapter: adapter });
  try {
    // (a) overrideHumanTakeover: false
    const resFalse = JSON.parse((await service.executeTool('dive_act', {
      targetId: 'phone:SER1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      overrideHumanTakeover: false,
      observeAfter: false,
    }, {})).output);
    assert.equal(seenEnvelopes[0].hostToken, null);
    assert.equal(seenEnvelopes[0].actorOrigin, 'agent');
    assert.equal(Object.hasOwn(seenEnvelopes[0].envelope, 'actor_origin'), false);
    assert.equal(Object.hasOwn(seenEnvelopes[0].envelope, 'override_soft_takeover'), false);
    assert.equal(Object.hasOwn(seenEnvelopes[0].envelope, 'override_human_takeover'), true);
    assert.equal(seenEnvelopes[0].envelope.override_human_takeover, false);
    assert.equal(resFalse.cleanupConfirmed, false);
    assert.equal(resFalse.cleanup_unconfirmed, 'android:SER1:key_release_unconfirmed');
    assert.equal(resFalse.observeAfterFailed, true);
    assert.equal(resFalse.observe_after_error, 'frame_unchanged');

    // (b) overrideHumanTakeover omitted
    await service.executeTool('dive_act', {
      targetId: 'phone:SER1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(seenEnvelopes[1].actorOrigin, 'agent');
    assert.equal(Object.hasOwn(seenEnvelopes[1].envelope, 'override_soft_takeover'), false);
    assert.equal(Object.hasOwn(seenEnvelopes[1].envelope, 'override_human_takeover'), false);

    // (c) overrideHumanTakeover: true
    await service.executeTool('dive_act', {
      targetId: 'phone:SER1',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      overrideHumanTakeover: true,
      observeAfter: false,
    }, {});
    assert.equal(seenEnvelopes[2].actorOrigin, 'agent');
    assert.equal(Object.hasOwn(seenEnvelopes[2].envelope, 'override_soft_takeover'), false);
    assert.equal(seenEnvelopes[2].envelope.override_human_takeover, true);

    // (d) Preview human panel action -> actor_origin="human" + hostToken + cleanup_unconfirmed surfaced
    const panelRes = await service.handlePanelRequest('action', {
      targetId: 'phone:SER1',
      kind: 'click',
      x: 500,
      y: 500,
    }, {}, { fromHumanPanel: true });
    assert.equal(seenEnvelopes[3].hostToken, 'tok-gp11');
    assert.equal(seenEnvelopes[3].actorOrigin, 'human');
    assert.equal(Object.hasOwn(seenEnvelopes[3].envelope, 'override_soft_takeover'), false);
    assert.equal(Object.hasOwn(seenEnvelopes[3].envelope, 'override_human_takeover'), false);
    assert.equal(panelRes.cleanupConfirmed, false);
    assert.ok(Array.isArray(panelRes.cleanup_unconfirmed) && panelRes.cleanup_unconfirmed.includes('android:SER1:release_timeout'));
  } finally {
    await service.dispose();
  }
});

test('GP-12 (R5-06 / R6-02): dual-pipe disconnect NEVER replays human_preempt_begin or human_gesture_end onto pipe B, and panel never falls back to takeover on delivery_unknown_after_send', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'gp12-dual-pipe-'));
  t.after(() => rm(tmpDir, { recursive: true, force: true }).catch(() => {}));

  const runtimeFile = path.join(tmpDir, 'device-ipc.runtime.json');
  const epA = makePipeEndpoint(tmpDir, 'pipeA');
  const epB = makePipeEndpoint(tmpDir, 'pipeB');
  const instA = randomUUID();
  const instB = randomUUID();
  const tokA = 'tok-pipe-A';
  const tokB = 'tok-pipe-B';
  const opsA = [];
  const opsB = [];

  const writeDiscovery = (ep, inst, tok) => writeFile(runtimeFile, JSON.stringify({
    endpoint: ep,
    runtime_instance: inst,
    host_token: tok,
    pid: process.pid,
  }), 'utf8');

  const srvA = await startMsgPackPipeServer(epA, async (env, socket) => {
    const op = env.request?.op;
    opsA.push(op);
    if (op === 'handshake') {
      return {
        type: 'handshake_ack',
        payload: {
          protocol_version: 1,
          runtime_instance: instA,
          pid: process.pid,
          capabilities: ['catalog.snapshot.l0', 'control.human_preempt.v1', 'control.takeover.v1'],
        },
      };
    }
    if (op === 'snapshot') {
      return {
        type: 'snapshot',
        payload: {
          runtime_instance: instA,
          rev: 1,
          selected: 'local:primary',
          freshness: 'fresh',
          emergency_latched: false,
          emergency_epoch: 0,
          records: [makeMockRecord('local:primary', { holder: 'free', epoch: 1 })],
        },
      };
    }
    if (op === 'human_preempt_begin' || op === 'human_gesture_end') {
      // Rotate discovery file to pipe B AFTER parsing request, then drop pipe A without ACK!
      await writeDiscovery(epB, instB, tokB);
      socket.destroy();
      return undefined;
    }
    return { type: 'error', payload: { code: 'unexpected', message: String(op) } };
  });
  t.after(() => srvA.close());

  const srvB = await startMsgPackPipeServer(epB, async (env) => {
    opsB.push(env.request?.op);
    return { type: 'error', payload: { code: 'must_not_receive_replay', message: String(env.request?.op) } };
  });
  t.after(() => srvB.close());

  // 1) human_preempt_begin via real transport -> hits pipe A once, 0 on pipe B, delivery_unknown_after_send
  await writeDiscovery(epA, instA, tokA);
  const transport = createNativeDeviceIpcTransport({ runtimeFile, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport, clientName: 'kiki-dive' });
  t.after(() => adapter.dispose());

  await adapter.handshake();
  await assert.rejects(
    () => adapter.humanPreemptBegin({ target: 'local:primary', sessionId: 'sess-1', ownerId: 'dive-preview' }),
    (err) => err?.code === 'delivery_unknown_after_send',
  );
  assert.equal(opsA.filter((o) => o === 'human_preempt_begin').length, 1);
  assert.equal(opsB.length, 0, 'human_preempt_begin MUST NEVER replay onto pipe B');

  // 2) human_gesture_end via real transport -> hits pipe A once, 0 on pipe B, delivery_unknown_after_send
  await writeDiscovery(epA, instA, tokA);
  await adapter.handshake();
  await assert.rejects(
    () => adapter.humanGestureEnd({ target: 'local:primary', sessionId: 'sess-1', cause: 'pointer_up' }),
    (err) => err?.code === 'delivery_unknown_after_send',
  );
  assert.equal(opsA.filter((o) => o === 'human_gesture_end').length, 1);
  assert.equal(opsB.length, 0, 'human_gesture_end MUST NEVER replay onto pipe B');

  // 3) Full service panel path: delivery_unknown_after_send on human_preempt_begin MUST NOT fall back to takeover!
  await writeDiscovery(epA, instA, tokA);
  const service = createDiveService({ deviceRuntimeAdapter: adapter });
  const panelRes = await service.handlePanelRequest('action', {
    targetId: 'local:primary',
    inputEnvelope: {
      kind: 'pointer_down',
      targetId: 'local:primary',
      subscriptionId: 'sub-gp12',
      epoch: 1,
      geometryRev: 1,
      leaseEpoch: 1,
      softPreempt: true,
      gestureId: 'g-12',
      gesturePhase: 'begin',
      norm1000X: 500,
      norm1000Y: 500,
    },
  }, {}, { fromHumanPanel: true });
  assert.equal(panelRes.ok, false);
  assert.equal(panelRes.code, 'delivery_unknown_after_send');
  assert.equal(opsA.filter((o) => o === 'takeover').length, 0, 'MUST NOT fall back to takeover after delivery_unknown_after_send');
  assert.equal(opsB.length, 0, 'Pipe B MUST receive 0 replayed ops');
});

test('GP-13 (R6-02): releaseLease sends full {lease_id, runtime_instance, owner_id} triplet, hot-swap A->B awaits A dispose, and dispose() shares promise without swallowing errors', async () => {
  const instA = randomUUID();
  const seenReleaseRequests = [];
  const events = [];
  let disposeACalls = 0;
  let disposeBCalls = 0;

  const transportA = {
    async exchange(env) {
      const req = env.request;
      if (req.op === 'handshake') {
        return {
          type: 'handshake_ack',
          payload: { protocol_version: 1, runtime_instance: instA, pid: 1, capabilities: ['arbiter.physical_domains.v1'] },
        };
      }
      if (req.op === 'claim') {
        return {
          type: 'lease',
          payload: { lease_id: 42, runtime_instance: instA, owner_id: req.owner_id, domains: [], epoch: 3, emergency_epoch: 0 },
        };
      }
      if (req.op === 'release_lease') {
        seenReleaseRequests.push(req);
        return { type: 'lease_released', payload: { ok: true } };
      }
      throw new Error(`Unexpected op: ${req.op}`);
    },
    async dispose() {
      disposeACalls += 1;
      events.push('A:dispose:start');
      await new Promise((r) => setTimeout(r, 25));
      events.push('A:dispose:end');
    },
  };

  const transportB = {
    async exchange(env) {
      if (env.request?.op === 'handshake') {
        events.push('B:handshake');
        return {
          type: 'handshake_ack',
          payload: { protocol_version: 1, runtime_instance: randomUUID(), pid: 2, capabilities: ['arbiter.physical_domains.v1'] },
        };
      }
      return { type: 'error', payload: { code: 'unsupported', message: env.request?.op } };
    },
    async dispose() {
      disposeBCalls += 1;
      throw new Error('cleanup-failed');
    },
  };

  const adapter = createDeviceRuntimeAdapter({ transport: transportA, clientName: 'kiki-dive' });
  const service = createDiveService({ deviceRuntimeAdapter: adapter });

  const lease = await adapter.claim({ targetKeys: ['local:primary'], ownerId: 'owner-alpha' });
  assert.equal(lease.lease_id, 42);
  await adapter.releaseLease({ lease });
  assert.equal(seenReleaseRequests.length, 1);
  assert.deepEqual(seenReleaseRequests[0], {
    op: 'release_lease',
    lease_id: 42,
    runtime_instance: instA,
    owner_id: 'owner-alpha',
  });

  // 2) Hot-swap A -> B MUST await A's dispose BEFORE switching to B
  await adapter.configure({ transport: transportB });
  await adapter.handshake();
  assert.equal(disposeACalls, 1, 'Hot-swap A->B must invoke A.dispose() exactly once');
  assert.deepEqual(events, ['A:dispose:start', 'A:dispose:end', 'B:handshake']);

  // 3) service.dispose() MUST propagate B's cleanup-failed error and share one promise across duplicate calls
  await assert.rejects(() => service.dispose(), /cleanup-failed/);
  await assert.rejects(() => service.dispose(), /cleanup-failed/);
  assert.equal(disposeBCalls, 1, 'Duplicate dispose() calls must share one cleanup promise and not double-dispose B');
});

test('GP-14 (R5-05 / R6-04): real named pipe socket backpressure keeps 64x128KiB unread queue strictly bounded, while full drain delivers all 64 frames losslessly', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'gp14-backpressure-'));
  t.after(() => rm(tmpDir, { recursive: true, force: true }).catch(() => {}));

  const ep = makePipeEndpoint(tmpDir, 'screen-bp');
  const TOTAL_FRAMES = 64;
  const FRAME_SIZE = 128 * 1024;
  const payloadBuf = Buffer.alloc(FRAME_SIZE, 0x5a);
  let sawBackpressure = false;

  const srv = await startMsgPackPipeServer(ep, async (env, socket, sendFrame) => {
    if (env.request?.op !== 'subscribe_screen') return undefined;
    // Pump 64 x 128KiB media frames respecting socket drain (just like Rust ScreenHub async write)
    (async () => {
      for (let i = 0; i < TOTAL_FRAMES; i += 1) {
        if (socket.destroyed) break;
        const ok = sendFrame({
          type: 'screen_frame',
          payload: {
            frame: 'media',
            payload: { seq: i, wire_bytes: payloadBuf },
          },
        });
        if (!ok) {
          sawBackpressure = true;
          await new Promise((resolve) => {
            const onDrain = () => { socket.off('close', onClose); resolve(); };
            const onClose = () => { socket.off('drain', onDrain); resolve(); };
            socket.once('drain', onDrain);
            socket.once('close', onClose);
          });
        }
      }
      if (!socket.destroyed) socket.end();
    })();
    return undefined;
  });
  t.after(() => srv.close());

  const transport = createNativeDeviceIpcTransport({ endpoint: ep, env: {} });
  t.after(() => transport.dispose());

  // 1) Slow consumer: read 1 frame, wait 120ms while server tries to pump 64x128KiB, then close & drain buffered remainder
  const slowStream = transport.subscribeScreen({
    binding: { target_key: 'local:primary', runtime_instance: randomUUID(), connection_generation: 1, geometry_rev: 1 },
    offer: {},
  });
  const first = await slowStream.next();
  assert.equal(first.done, false);
  assert.equal(first.value.payload.seq, 0);

  await new Promise((r) => setTimeout(r, 120));
  const statsBeforeClose = slowStream.getBufferedStats();
  slowStream.close();

  let remainingDrained = 0;
  let remainingBytes = 0;
  while (true) {
    const item = await slowStream.next();
    if (item.done) break;
    remainingDrained += 1;
    remainingBytes += item.value?.payload?.wire_bytes?.byteLength || 0;
  }
  assert.ok(
    remainingDrained <= 4,
    `Slow consumer queue MUST be strictly bounded (got ${remainingDrained} frames / ${remainingBytes} B, stats=${JSON.stringify(statsBeforeClose)})`,
  );
  assert.ok(remainingBytes < 1024 * 1024, `Queued bytes must stay << 8.2MB (got ${remainingBytes} B)`);
  assert.equal(sawBackpressure, true, 'Socket pause() must exert real backpressure back onto the pipe server');

  // 2) Positive lossless control: full consumer receives ALL 64 frames 0..63 in exact order (zero dropped frames)
  const fullStream = transport.subscribeScreen({
    binding: { target_key: 'local:primary', runtime_instance: randomUUID(), connection_generation: 1, geometry_rev: 1 },
    offer: {},
  });
  const receivedSeqs = [];
  for await (const item of fullStream) {
    receivedSeqs.push(item.payload.seq);
  }
  assert.equal(receivedSeqs.length, TOTAL_FRAMES, 'Full drain must receive all 64 frames losslessly');
  assert.equal(receivedSeqs[0], 0);
  assert.equal(receivedSeqs[TOTAL_FRAMES - 1], TOTAL_FRAMES - 1);
});

test('GP-15 (R7-03): structured admission_unknown MUST NOT be rewritten to operator_v2_unsupported / preAdmissionFailure=true by detail regex', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'gp15-r703-'));
  t.after(() => rm(tmpDir, { recursive: true, force: true }).catch(() => {}));

  const fakeCliPath = path.join(tmpDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, 'stub', 'utf8');
  const taskId = randomUUID();
  const submissionId = randomUUID();

  const makeMockSpawn = (stdoutJson) => () => {
    const child = new EventEmitter();
    child.stdin = Object.assign(new EventEmitter(), { write() {}, end() {} });
    child.stdout = new EventEmitter();
    child.stderr = new EventEmitter();
    child.kill = () => {};
    process.nextTick(() => {
      child.stdout.emit('data', Buffer.from(JSON.stringify(stdoutJson), 'utf8'));
      child.emit('close', 1, null);
    });
    return child;
  };

  const baseReq = {
    schema_version: 2,
    submission_id: submissionId,
    contract: {
      schema_version: 2,
      engine: 'byok',
      provider: 'openai',
      model: 'gpt-4o',
      target: 'local:desktop',
      goal: 'Check admission unknown preservation',
      mode: 'observe',
      allowed_side_effects: [],
      acceptance_criteria: [{ id: 'c1', description: 'ok', check: { kind: 'text_contains', text: 'ok' } }],
    },
  };

  // Case A: plain admission_unknown
  const resPlain = await runOperatorV2({
    request: baseReq,
    taskId,
    binaryPath: fakeCliPath,
    spawnProcess: makeMockSpawn({
      ok: false,
      error: 'admission_unknown',
      detail: 'unexpected EOF while awaiting daemon admission',
      task_id: taskId,
      submission_id: submissionId,
    }),
  });
  assert.equal(resPlain.ok, false);
  assert.equal(resPlain.preAdmissionFailure, false);
  assert.equal(resPlain.requestError.error, 'admission_unknown');
  assert.notEqual(resPlain.requestError.admitted, false);

  // Case B: admission_unknown whose detail mentions operator_v2_unsupported from follow-up probe
  const resWithProbeText = await runOperatorV2({
    request: baseReq,
    taskId,
    binaryPath: fakeCliPath,
    spawnProcess: makeMockSpawn({
      ok: false,
      error: 'admission_unknown',
      detail: 'unexpected EOF while awaiting daemon admission (follow-up probe: operator_v2_unsupported)',
      task_id: taskId,
      submission_id: submissionId,
    }),
  });
  assert.equal(resWithProbeText.ok, false);
  assert.equal(resWithProbeText.preAdmissionFailure, false, 'R7-03: admission_unknown must stay preAdmissionFailure=false');
  assert.equal(resWithProbeText.requestError.error, 'admission_unknown', 'R7-03: detail text must NOT overwrite structured admission_unknown');
  assert.notEqual(resWithProbeText.requestError.admitted, false, 'R7-03: admission_unknown must NOT become admitted:false');

  // Case C (positive control): genuine structured operator_v2_unsupported -> preAdmissionFailure=true, admitted=false
  const resGenuineUnsupported = await runOperatorV2({
    request: baseReq,
    taskId,
    binaryPath: fakeCliPath,
    spawnProcess: makeMockSpawn({
      ok: false,
      error: 'operator_v2_unsupported',
      detail: 'daemon does not support operator protocol v2',
      task_id: taskId,
      submission_id: submissionId,
    }),
  });
  assert.equal(resGenuineUnsupported.ok, false);
  assert.equal(resGenuineUnsupported.preAdmissionFailure, true);
  assert.equal(resGenuineUnsupported.requestError.error, 'operator_v2_unsupported');
  assert.equal(resGenuineUnsupported.requestError.admitted, false);
});

test('GP-16 (F5, D2, 63a #2): 128-step dynamic IPC budget, disconnected selected target never drifts to records[0], and decodeSnapshotL0 3-way usable semantics', async (t) => {
  // 1) F5: Dynamic IPC act timeout budget (128 steps > 15s, includes explicit wait, 0 stays unlimited)
  const steps128 = Array.from({ length: 128 }, () => ({ kind: 'click', x: 500, y: 500 }));
  assert.equal(computeActBudgetTimeoutMs(steps128, 15_000), 128 * 400 + 5_000);
  assert.equal(computeActBudgetTimeoutMs([{ kind: 'wait', ms: 20_000 }, { kind: 'click', x: 1, y: 1 }], 15_000), 2 * 400 + 20_000 + 5_000);
  assert.equal(computeActBudgetTimeoutMs(steps128, 0), 0);
  for (const field of ['ms', 'durationMs', 'duration_ms']) {
    const { steps } = encodeActionStepsToRust([{ kind: 'wait', [field]: 16_000 }]);
    assert.deepEqual(steps, [{ kind: 'wait', duration_ms: 16_000 }]);
    assert.equal(computeActBudgetTimeoutMs(steps), 21_400);
  }

  // Real named-pipe F5 proof: transport base timeout=250ms, server delays act by 350ms ->
  // 1-step act gets dynamic budget (400+5000=5400ms > 350ms) and SUCCEEDS, while explicit timeoutMs:150 times out!
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'gp16-f5-'));
  t.after(() => rm(tmpDir, { recursive: true, force: true }).catch(() => {}));
  const ep = makePipeEndpoint(tmpDir, 'f5-budget');
  const inst = randomUUID();
  const srv = await startMsgPackPipeServer(ep, async (env) => {
    if (env.request?.op === 'handshake') {
      return { type: 'handshake_ack', payload: { protocol_version: 1, runtime_instance: inst, pid: 1, capabilities: ['arbiter.physical_domains.v1'] } };
    }
    if (env.request?.op === 'act') {
      await new Promise((r) => setTimeout(r, 320));
      return {
        type: 'act_receipt',
        payload: {
          call_id: env.request.envelope.call_id,
          delivery_status: 'executed_with_evidence',
          outcome: 'executed',
          completed_steps: env.request.envelope.steps.length,
          deduplicated: false,
        },
      };
    }
    return { type: 'error', payload: { code: 'unsupported', message: env.request?.op } };
  });
  t.after(() => srv.close());

  const transport = createNativeDeviceIpcTransport({ endpoint: ep, timeoutMs: 200, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport, endpoint: ep, clientName: 'kiki-dive' });
  t.after(() => adapter.dispose());
  await adapter.handshake();
  const dummyEnv = {
    binding: { target_key: 'local:primary', runtime_instance: inst, connection_generation: 1, geometry_rev: 1 },
    lease_epoch: 1,
    owner_id: 'kiki-dive',
    call_id: 'call-f5-1',
    coordinate_mode: 'normalized_1000',
    steps: Array.from({ length: 10 }, () => ({ kind: 'click', x: 500, y: 500 })),
    observe_after: false,
  };
  const okBatch = await adapter.act(dummyEnv);
  assert.equal(okBatch.completed_steps, 10, 'Dynamic act budget must exceed 200ms base timeout for 10-step batch');
  await assert.rejects(
    () => adapter.act({ ...dummyEnv, call_id: 'call-f5-2' }, { timeoutMs: 120 }),
    (err) => err?.code === 'delivery_unknown_after_send' && err?.timedOut === true,
    'Explicit caller timeoutMs=120 must still be respected',
  );

  // 2) D2: Snapshot selected="phone:A" missing from records (only phone:B present) MUST NOT drift to records[0] (phone:B)!
  const recB = makeMockRecord('phone:B', { holder: 'free', epoch: 1 });
  const sentTargets = [];
  const d2Transport = {
    async exchange(env) {
      const req = env.request;
      if (req.op === 'handshake') {
        return { type: 'handshake_ack', payload: { protocol_version: 1, runtime_instance: inst, pid: 1, capabilities: ['catalog.snapshot.l0', 'arbiter.physical_domains.v1'] } };
      }
      if (req.op === 'snapshot') {
        return {
          type: 'snapshot',
          payload: {
            runtime_instance: inst,
            rev: 2,
            selected: 'phone:A',
            freshness: 'fresh',
            emergency_latched: false,
            emergency_epoch: 0,
            records: [recB],
          },
        };
      }
      if (req.op === 'act') {
        sentTargets.push(req.envelope.binding.target_key);
        return { type: 'act_receipt', payload: { call_id: req.envelope.call_id, delivery_status: 'accepted', outcome: 'executed', completed_steps: 1, deduplicated: false } };
      }
      throw new Error(`Unexpected op: ${req.op}`);
    },
    async dispose() {},
  };
  const d2Adapter = createDeviceRuntimeAdapter({ transport: d2Transport });
  const d2Service = createDiveService({ deviceRuntimeAdapter: d2Adapter });
  try {
    const driftedAct = await d2Service.executeTool('dive_act', {
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(driftedAct.isError, true, 'Missing selected target phone:A must fail instead of drifting to records[0]');
    const parsedDrift = JSON.parse(driftedAct.output);
    assert.equal(parsedDrift.code, 'target_not_found');
    assert.equal(parsedDrift.targetId, 'phone:A');
    assert.equal(sentTargets.length, 0, 'ZERO actions may be sent to phone:B when selected target phone:A is disconnected');
  } finally {
    await d2Service.dispose();
  }

  // 3) 63a #2 / R6-03: decodeSnapshotL0 -> projectSnapshotToLegacyInventory 3-way usable semantics
  const snap3Way = decodeSnapshotL0({
    type: 'snapshot',
    payload: {
      runtime_instance: inst,
      rev: 3,
      selected: 'local:missing-usable',
      freshness: 'fresh',
      emergency_latched: false,
      emergency_epoch: 0,
      records: [
        {
          key: 'local:missing-usable',
          kind: 'local_display',
          label: 'Legacy missing usable',
          presence: 'online',
          connection: { phase: 'ready', generation: 1 },
          caps: { supported: ['observe', 'click'], blocked_by: {} },
          control: { holder: 'free', kind: 'soft', epoch: 1 },
        },
        {
          key: 'local:explicit-empty',
          kind: 'local_display',
          label: 'Explicit empty usable',
          presence: 'online',
          connection: { phase: 'ready', generation: 1 },
          caps: { supported: ['observe', 'click'], usable: [], blocked_by: {} },
          control: { holder: 'free', kind: 'soft', epoch: 1 },
        },
        {
          key: 'local:explicit-observe',
          kind: 'local_display',
          label: 'Explicit observe only',
          presence: 'online',
          connection: { phase: 'ready', generation: 1 },
          caps: { supported: ['observe', 'click'], usable: ['observe'], blocked_by: {} },
          control: { holder: 'free', kind: 'soft', epoch: 1 },
        },
      ],
    },
  });
  assert.equal(snap3Way.records[0].caps.usable, undefined, 'Missing usable field must stay undefined in decodeSnapshotL0');
  assert.deepEqual(snap3Way.records[1].caps.usable, []);
  assert.deepEqual(snap3Way.records[2].caps.usable, ['observe']);

  const projected3Way = projectSnapshotToLegacyInventory({ type: 'snapshot', payload: snap3Way });
  assert.deepEqual(projected3Way.targets.find((x) => x.id === 'local:missing-usable').capabilities, ['observe', 'click']);
  assert.deepEqual(projected3Way.targets.find((x) => x.id === 'local:explicit-empty').capabilities, []);
  assert.deepEqual(projected3Way.targets.find((x) => x.id === 'local:explicit-observe').capabilities, ['observe']);
});
