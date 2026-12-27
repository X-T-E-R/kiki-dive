/**
 * Unified Dive Preview InputRouter.
 *
 * Implements:
 *   1. Single reversible coordinate pipeline matching FrameSink's drawn canvas:
 *      inner-canvas point -> inverse clockwise rotation (0/90/180/270) -> full source px
 *      -> strict `contentRect` hit test (black bars outside `contentRect` return `inside: false`!)
 *      -> content-relative `normalized_1000` + `nativeX/nativeY`.
 *   2. Exact inverse (`nativePointToSurface`) for reticle/action overlays (< 0.5px error).
 *   3. Every emitted input & release envelope binds the ORIGINATING
 *      `(targetId, subscriptionId, epoch, geometryRev, leaseEpoch, seq, pointerId)` —
 *      never re-reading a later picker selection on release!
 *   4. Physical input lock when session is `lost`, `closed`, `idle`, `connecting`, or `paused`.
 *   5. Target-switch, pointercancel, and window-blur release + late old-generation UP discard.
 *   6. Atomic soft-takeover first-DOWN flag (`softPreempt: true`) driven solely by authoritative
 *      `control.policy.last_actor_wins` (never prefix-forced or optimistically flipping UI).
 */

import { createInputEnvelope, isEpochCurrent } from './wire-v2.mjs';

function clamp(v, min, max) {
  return Math.max(min, Math.min(max, v));
}

export function normalizeRotation(rot) {
  const r = ((Math.round(Number(rot) || 0) % 360) + 360) % 360;
  if (r === 90 || r === 180 || r === 270) return r;
  return 0;
}

/**
 * Compute proportional fit layout for the rendered full source frame
 * `(sourceWidth, sourceHeight)` rotated clockwise by `rotation` inside `(stageWidth, stageHeight)`.
 */
export function computeProportionalStageLayout({
  stageWidth,
  stageHeight,
  sourceWidth,
  sourceHeight,
  rotation = 0,
  padding = 0,
}) {
  const rot = normalizeRotation(rotation);
  const effW = (rot === 90 || rot === 270) ? sourceHeight : sourceWidth;
  const effH = (rot === 90 || rot === 270) ? sourceWidth : sourceHeight;
  const availW = Math.max(1, stageWidth - padding * 2);
  const availH = Math.max(1, stageHeight - padding * 2);
  if (!effW || !effH) {
    return {
      offsetX: padding,
      offsetY: padding,
      width: availW,
      height: availH,
      scale: 1,
      effectiveSourceW: 1,
      effectiveSourceH: 1,
      rotation: rot,
    };
  }
  const scale = Math.min(availW / effW, availH / effH);
  const width = effW * scale;
  const height = effH * scale;
  const offsetX = padding + (availW - width) / 2;
  const offsetY = padding + (availH - height) / 2;
  return {
    offsetX,
    offsetY,
    width,
    height,
    scale,
    effectiveSourceW: effW,
    effectiveSourceH: effH,
    rotation: rot,
  };
}

/**
 * Single reversible coordinate mapping aligned with FrameSink's full-frame rotated draw:
 *   1. Convert UI point inside inner canvas (`layout`) to `[0..1] x [0..1]` rendered frame.
 *   2. Apply inverse clockwise display rotation back to unrotated full source pixels `[0..srcW] x [0..srcH]`.
 *   3. Check strict containment inside `contentRect`: clicks on letterbox/pillarbox black bars
 *      outside `contentRect` return `inside: false` and are rejected by InputRouter.
 */
export function surfacePointToNative(uiX, uiY, layout, geometry) {
  const srcW = Math.max(1, Number(geometry?.sourceWidth ?? geometry?.source_px?.[0] ?? 1));
  const srcH = Math.max(1, Number(geometry?.sourceHeight ?? geometry?.source_px?.[1] ?? 1));
  const rawCr = geometry?.contentRect || geometry?.content_rect || null;
  const contentRect = rawCr && Number(rawCr.width) > 0 && Number(rawCr.height) > 0
    ? {
        x: Number(rawCr.x) || 0,
        y: Number(rawCr.y) || 0,
        width: Number(rawCr.width),
        height: Number(rawCr.height),
      }
    : { x: 0, y: 0, width: srcW, height: srcH };
  const rot = normalizeRotation(geometry?.rotation ?? layout?.rotation ?? 0);

  const EPS = 1e-6;
  const relX = (uiX - layout.offsetX) / Math.max(1e-6, layout.width);
  const relY = (uiY - layout.offsetY) / Math.max(1e-6, layout.height);
  const insideLayout = relX >= -EPS && relX <= 1 + EPS && relY >= -EPS && relY <= 1 + EPS;
  const u = clamp(relX, 0, 1);
  const v = clamp(relY, 0, 1);

  // Inverse clockwise display rotation back to unrotated full source space [0..1]
  let srcNormX = u;
  let srcNormY = v;
  if (rot === 90) {
    srcNormX = v;
    srcNormY = 1 - u;
  } else if (rot === 180) {
    srcNormX = 1 - u;
    srcNormY = 1 - v;
  } else if (rot === 270) {
    srcNormX = 1 - v;
    srcNormY = u;
  }

  const rawNativeX = srcNormX * srcW;
  const rawNativeY = srcNormY * srcH;
  const insideContent = rawNativeX >= contentRect.x - EPS
    && rawNativeX <= contentRect.x + contentRect.width + EPS
    && rawNativeY >= contentRect.y - EPS
    && rawNativeY <= contentRect.y + contentRect.height + EPS;
  const inside = insideLayout && insideContent;

  const nativeX = clamp(rawNativeX, contentRect.x, contentRect.x + contentRect.width);
  const nativeY = clamp(rawNativeY, contentRect.y, contentRect.y + contentRect.height);
  const cxNorm = clamp((nativeX - contentRect.x) / Math.max(1e-6, contentRect.width), 0, 1);
  const cyNorm = clamp((nativeY - contentRect.y) / Math.max(1e-6, contentRect.height), 0, 1);
  const norm1000X = clamp(Math.round(cxNorm * 1000), 0, 1000);
  const norm1000Y = clamp(Math.round(cyNorm * 1000), 0, 1000);

  return {
    inside,
    nativeX,
    nativeY,
    norm01X: cxNorm,
    norm01Y: cyNorm,
    norm1000X,
    norm1000Y,
  };
}

/**
 * Exact inverse of `surfacePointToNative` for rendering overlays/reticles on canvas.
 */
export function nativePointToSurface(nativeX, nativeY, layout, geometry) {
  const srcW = Math.max(1, Number(geometry?.sourceWidth ?? geometry?.source_px?.[0] ?? 1));
  const srcH = Math.max(1, Number(geometry?.sourceHeight ?? geometry?.source_px?.[1] ?? 1));
  const rot = normalizeRotation(geometry?.rotation ?? layout?.rotation ?? 0);

  const srcNormX = clamp(nativeX / srcW, 0, 1);
  const srcNormY = clamp(nativeY / srcH, 0, 1);

  // Forward clockwise display rotation
  let u = srcNormX;
  let v = srcNormY;
  if (rot === 90) {
    u = 1 - srcNormY;
    v = srcNormX;
  } else if (rot === 180) {
    u = 1 - srcNormX;
    v = 1 - srcNormY;
  } else if (rot === 270) {
    u = srcNormY;
    v = 1 - srcNormX;
  }

  return {
    uiX: layout.offsetX + u * layout.width,
    uiY: layout.offsetY + v * layout.height,
    pctX: u * 100,
    pctY: v * 100,
  };
}

export function createInputRouter({
  onEmitInput = null,
  onInputBlocked = null,
} = {}) {
  let binding = {
    subscriptionId: '',
    targetKey: '',
    epoch: 0,
    geometryRev: 0,
    leaseEpoch: 0,
    supportsSoftTakeover: false,
  };
  let controlState = {
    holder: 'free',
    kind: 'soft',
    emergencyLatched: false,
  };
  let sessionPhase = 'idle'; // 'idle' | 'connecting' | 'streaming' | 'degraded' | 'paused' | 'lost' | 'closed'
  let readOnlyPreview = false;
  let inputSeq = 0;

  // Track currently pressed pointers and keys bound to the exact target & epoch when pressed
  const activePointers = new Map(); // pointerId -> { targetKey, subscriptionId, epoch, geometryRev, leaseEpoch, nativeX, nativeY, norm1000X, norm1000Y, button }
  const activeKeys = new Map(); // code -> { targetKey, subscriptionId, epoch, geometryRev, leaseEpoch, key }
  const discardedStalePointers = new Set();

  function nextSeq() {
    inputSeq = (inputSeq + 1) >>> 0;
    return inputSeq;
  }

  function emitEnvelope(kind, payload, overrideBinding = null) {
    const b = overrideBinding || binding;
    const env = createInputEnvelope({
      targetId: b.targetKey,
      subscriptionId: b.subscriptionId,
      epoch: b.epoch,
      geometryRev: b.geometryRev,
      leaseEpoch: b.leaseEpoch,
      seq: nextSeq(),
      pointerId: payload.pointerId ?? 0,
      kind,
      ...payload,
    });
    if (typeof onEmitInput === 'function') {
      onEmitInput(env);
    }
    return env;
  }

  function block(reason, extra = {}) {
    if (typeof onInputBlocked === 'function') {
      onInputBlocked({ reason, targetKey: binding.targetKey, epoch: binding.epoch, ...extra });
    }
    return { accepted: false, reason, ...extra };
  }

  function canAcceptInteractiveInput({ allowSoftPreempt = false } = {}) {
    if (
      sessionPhase === 'lost'
      || sessionPhase === 'closed'
      || sessionPhase === 'idle'
      || sessionPhase === 'connecting'
      || sessionPhase === 'paused'
    ) {
      return { ok: false, reason: sessionPhase === 'lost' ? 'target_lost_frozen' : `session_${sessionPhase}` };
    }
    if (controlState.emergencyLatched) {
      return { ok: false, reason: 'emergency_latched' };
    }
    if (readOnlyPreview) {
      return { ok: false, reason: 'read_only_preview' };
    }
    if (controlState.holder === 'human') {
      return { ok: true, preempted: false };
    }
    if (allowSoftPreempt && Boolean(binding.supportsSoftTakeover)) {
      return { ok: true, preempted: true };
    }
    return { ok: false, reason: 'takeover_required' };
  }

  function releaseAllActiveInputs(reason = 'target_switch_release') {
    const released = [];
    for (const [pointerId, ptr] of activePointers.entries()) {
      discardedStalePointers.add(pointerId);
      const env = emitEnvelope('pointer_cancel', {
        pointerId,
        nativeX: ptr.nativeX,
        nativeY: ptr.nativeY,
        norm1000X: ptr.norm1000X,
        norm1000Y: ptr.norm1000Y,
        button: ptr.button,
        reason,
      }, ptr);
      released.push(env);
    }
    activePointers.clear();

    for (const [code, keyRec] of activeKeys.entries()) {
      const env = emitEnvelope('key_up', {
        pointerId: 0,
        key: keyRec.key,
        code,
        reason,
      }, keyRec);
      released.push(env);
    }
    activeKeys.clear();
    return released;
  }

  return {
    setBinding(nextBinding) {
      const nextLease = nextBinding.leaseEpoch !== undefined
        ? (typeof nextBinding.leaseEpoch === 'bigint'
          ? nextBinding.leaseEpoch
          : Math.max(0, Math.trunc(Number(nextBinding.leaseEpoch) || 0)))
        : binding.leaseEpoch;
      binding = {
        ...binding,
        ...nextBinding,
        epoch: (nextBinding.epoch ?? binding.epoch) >>> 0,
        geometryRev: (nextBinding.geometryRev ?? binding.geometryRev) >>> 0,
        leaseEpoch: nextLease,
      };
    },

    setControlState(nextControl) {
      controlState = { ...controlState, ...nextControl };
    },

    setSessionPhase(phase) {
      sessionPhase = phase;
      if (phase === 'lost' || phase === 'closed') {
        activePointers.clear();
        activeKeys.clear();
      }
    },

    setReadOnlyPreview(val) {
      readOnlyPreview = Boolean(val);
    },

    getActiveInputCounts() {
      return { pointers: activePointers.size, keys: activeKeys.size };
    },

    beginTargetSwitch() {
      return releaseAllActiveInputs('target_switch_release');
    },

    releaseAllActiveInputs,

    handlePointerDown({ pointerId = 1, uiX, uiY, button = 'left', layout, geometry, modifiers = [] }) {
      discardedStalePointers.delete(pointerId);
      const mapped = surfacePointToNative(uiX, uiY, layout, geometry);
      if (!mapped.inside) {
        return block('outside_surface');
      }
      const gate = canAcceptInteractiveInput({ allowSoftPreempt: true });
      if (!gate.ok) {
        return block(gate.reason);
      }

      // Never optimistically flip controlState.holder = 'human' or fire a separate RPC:
      // stamp `softPreempt: true` atomically on the single pointer_down envelope so the
      // backend executes takeover + DOWN together and confirms via receipt.
      const softPreempted = Boolean(gate.preempted);
      const stamped = {
        targetKey: binding.targetKey,
        subscriptionId: binding.subscriptionId,
        epoch: binding.epoch,
        geometryRev: binding.geometryRev,
        leaseEpoch: binding.leaseEpoch,
        nativeX: mapped.nativeX,
        nativeY: mapped.nativeY,
        norm1000X: mapped.norm1000X,
        norm1000Y: mapped.norm1000Y,
        button,
      };
      activePointers.set(pointerId, stamped);

      const envelope = emitEnvelope('pointer_down', {
        pointerId,
        button,
        modifiers,
        softPreempt: softPreempted,
        nativeX: mapped.nativeX,
        nativeY: mapped.nativeY,
        norm1000X: mapped.norm1000X,
        norm1000Y: mapped.norm1000Y,
      }, stamped);
      return { accepted: true, softPreempted, mapped, envelope };
    },

    handlePointerMove({ pointerId = 1, uiX, uiY, layout, geometry }) {
      const ptr = activePointers.get(pointerId);
      if (!ptr) {
        const mapped = surfacePointToNative(uiX, uiY, layout, geometry);
        return { accepted: false, reason: 'hover_only', mapped };
      }
      if (sessionPhase === 'lost' || sessionPhase === 'closed' || sessionPhase === 'paused' || controlState.emergencyLatched) {
        activePointers.delete(pointerId);
        return block(sessionPhase === 'lost' ? 'target_lost_frozen' : (controlState.emergencyLatched ? 'emergency_latched' : `session_${sessionPhase}`));
      }
      if (ptr.targetKey !== binding.targetKey || !isEpochCurrent(binding.epoch, ptr.epoch) || ptr.subscriptionId !== binding.subscriptionId) {
        activePointers.delete(pointerId);
        return block('stale_pointer_epoch');
      }
      const mapped = surfacePointToNative(uiX, uiY, layout, geometry);
      ptr.nativeX = mapped.nativeX;
      ptr.nativeY = mapped.nativeY;
      ptr.norm1000X = mapped.norm1000X;
      ptr.norm1000Y = mapped.norm1000Y;
      const envelope = emitEnvelope('pointer_move', {
        pointerId,
        button: ptr.button,
        nativeX: mapped.nativeX,
        nativeY: mapped.nativeY,
        norm1000X: mapped.norm1000X,
        norm1000Y: mapped.norm1000Y,
      }, ptr);
      return { accepted: true, mapped, envelope };
    },

    handlePointerUp({ pointerId = 1, uiX, uiY, layout, geometry, sourceEpoch = null }) {
      if (discardedStalePointers.has(pointerId)) {
        discardedStalePointers.delete(pointerId);
        return block('discarded_stale_pointer_up');
      }
      const ptr = activePointers.get(pointerId);
      activePointers.delete(pointerId);
      if (!ptr) {
        return block('no_matching_pointer_down');
      }
      if (sourceEpoch !== null && !isEpochCurrent(binding.epoch, sourceEpoch)) {
        return block('stale_pointer_epoch');
      }
      if (ptr.targetKey !== binding.targetKey || !isEpochCurrent(binding.epoch, ptr.epoch) || ptr.subscriptionId !== binding.subscriptionId) {
        return block('stale_pointer_epoch');
      }
      if (sessionPhase === 'lost' || sessionPhase === 'closed' || sessionPhase === 'paused' || controlState.emergencyLatched) {
        return block(sessionPhase === 'lost' ? 'target_lost_frozen' : (controlState.emergencyLatched ? 'emergency_latched' : `session_${sessionPhase}`));
      }
      const mapped = surfacePointToNative(uiX, uiY, layout, geometry);
      const envelope = emitEnvelope('pointer_up', {
        pointerId,
        button: ptr.button,
        nativeX: mapped.nativeX,
        nativeY: mapped.nativeY,
        norm1000X: mapped.norm1000X,
        norm1000Y: mapped.norm1000Y,
      }, ptr);
      return { accepted: true, mapped, envelope };
    },

    handlePointerCancel({ pointerId = 1, reason = 'pointer_cancel' } = {}) {
      discardedStalePointers.delete(pointerId);
      const ptr = activePointers.get(pointerId);
      activePointers.delete(pointerId);
      if (!ptr) return block('no_matching_pointer_down');
      const envelope = emitEnvelope('pointer_cancel', {
        pointerId,
        button: ptr.button,
        nativeX: ptr.nativeX,
        nativeY: ptr.nativeY,
        norm1000X: ptr.norm1000X,
        norm1000Y: ptr.norm1000Y,
        reason,
      }, ptr);
      return { accepted: true, envelope };
    },

    handleWheel({ uiX, uiY, deltaX = 0, deltaY = 0, layout, geometry }) {
      const gate = canAcceptInteractiveInput({ allowSoftPreempt: false });
      if (!gate.ok) return block(gate.reason);
      const mapped = surfacePointToNative(uiX, uiY, layout, geometry);
      if (!mapped.inside) return block('outside_surface');
      const envelope = emitEnvelope('wheel', {
        pointerId: 0,
        deltaX,
        deltaY,
        nativeX: mapped.nativeX,
        nativeY: mapped.nativeY,
        norm1000X: mapped.norm1000X,
        norm1000Y: mapped.norm1000Y,
      });
      return { accepted: true, mapped, envelope };
    },

    handleKeyDown({ key, code = key, modifiers = [] }) {
      const gate = canAcceptInteractiveInput({ allowSoftPreempt: false });
      if (!gate.ok) return block(gate.reason);
      const stamped = {
        targetKey: binding.targetKey,
        subscriptionId: binding.subscriptionId,
        epoch: binding.epoch,
        geometryRev: binding.geometryRev,
        leaseEpoch: binding.leaseEpoch,
        key,
      };
      activeKeys.set(code, stamped);
      const envelope = emitEnvelope('key_down', { pointerId: 0, key, code, modifiers }, stamped);
      return { accepted: true, envelope };
    },

    handleKeyUp({ key, code = key }) {
      const keyRec = activeKeys.get(code);
      activeKeys.delete(code);
      if (!keyRec) return block('no_matching_key_down');
      if (keyRec.targetKey !== binding.targetKey || !isEpochCurrent(binding.epoch, keyRec.epoch) || keyRec.subscriptionId !== binding.subscriptionId) {
        return block('stale_key_epoch');
      }
      if (sessionPhase === 'lost' || sessionPhase === 'closed' || sessionPhase === 'paused' || controlState.emergencyLatched) {
        return block(sessionPhase === 'lost' ? 'target_lost_frozen' : (controlState.emergencyLatched ? 'emergency_latched' : `session_${sessionPhase}`));
      }
      const envelope = emitEnvelope('key_up', { pointerId: 0, key, code }, keyRec);
      return { accepted: true, envelope };
    },
  };
}
