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
 *   5. Target-switch, pointercancel, stream-close, and window-blur release + late old-generation UP discard.
 *   6. First-touch human preemption (`softPreempt: true`) for pointer, keyboard, and wheel inputs
 *      whenever control is not already held by the user — no "click Takeover first" gate in Free/Agent
 *      states, and continuous gesture tracking with NO idle/10s timeout cutting off long presses.
 */

import { createInputEnvelope, safeEpoch, isEpochCurrent } from './wire-v2.mjs';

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
    bindingRef: '',
    runtimeInstance: '',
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
  let imeComposing = false;
  let inputSeq = 0;
  let gestureSeq = 0;
  let activeGestureId = null;
  let gestureStartedAtMs = 0;

  // Track currently pressed pointers and keys bound to the exact target & epoch when pressed
  const activePointers = new Map(); // pointerId -> { targetKey, subscriptionId, epoch, geometryRev, leaseEpoch, gestureId, nativeX, nativeY, norm1000X, norm1000Y, button }
  const activeKeys = new Map(); // code -> { targetKey, subscriptionId, epoch, geometryRev, leaseEpoch, gestureId, key }
  const discardedStalePointers = new Set();

  function nextSeq() {
    inputSeq = (inputSeq + 1) >>> 0;
    return inputSeq;
  }

  function ensureGestureStarted() {
    if (!activeGestureId) {
      activeGestureId = `gesture-${++gestureSeq}`;
      gestureStartedAtMs = Date.now();
      return { gestureId: activeGestureId, gesturePhase: 'begin' };
    }
    return { gestureId: activeGestureId, gesturePhase: 'active' };
  }

  function finishGestureIfIdle(fallbackGestureId = null) {
    if (activePointers.size === 0 && activeKeys.size === 0) {
      const endingId = activeGestureId || fallbackGestureId || null;
      activeGestureId = null;
      gestureStartedAtMs = 0;
      return { gestureId: endingId, gesturePhase: 'end' };
    }
    return { gestureId: activeGestureId || fallbackGestureId || null, gesturePhase: 'active' };
  }

  function emitEnvelope(kind, payload, overrideBinding = null) {
    const b = overrideBinding || binding;
    const env = createInputEnvelope({
      targetId: b.targetKey,
      subscriptionId: b.subscriptionId,
      ...(b.bindingRef ? { bindingRef: b.bindingRef } : {}),
      ...(b.runtimeInstance ? { runtimeInstance: b.runtimeInstance } : {}),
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

  function canAcceptInteractiveInput() {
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
    // ManualLock still needs a connection-bound gesture for EOF cleanup.
    if (activeGestureId !== null) {
      return { ok: true, preempted: false };
    }
    return { ok: true, preempted: true };
  }

  function releaseAllActiveInputs(reason = 'target_switch_release') {
    const released = [];
    const closingGestureId = activeGestureId;
    const pointerEntries = Array.from(activePointers.entries());
    const keyEntries = Array.from(activeKeys.entries());
    const totalToRelease = pointerEntries.length + keyEntries.length;
    activePointers.clear();
    activeKeys.clear();
    activeGestureId = null;
    gestureStartedAtMs = 0;

    let emittedIndex = 0;
    for (const [pointerId, ptr] of pointerEntries) {
      emittedIndex += 1;
      const isLast = emittedIndex === totalToRelease;
      discardedStalePointers.add(pointerId);
      const env = emitEnvelope('pointer_cancel', {
        pointerId,
        nativeX: ptr.nativeX,
        nativeY: ptr.nativeY,
        norm1000X: ptr.norm1000X,
        norm1000Y: ptr.norm1000Y,
        button: ptr.button,
        reason,
        ...(ptr.gestureId || closingGestureId ? { gestureId: ptr.gestureId || closingGestureId } : {}),
        ...(isLast ? { gesturePhase: 'end' } : { gesturePhase: 'active' }),
      }, ptr);
      released.push(env);
    }

    for (const [code, keyRec] of keyEntries) {
      emittedIndex += 1;
      const isLast = emittedIndex === totalToRelease;
      const env = emitEnvelope('key_up', {
        pointerId: 0,
        key: keyRec.key,
        code,
        reason,
        ...(keyRec.gestureId || closingGestureId ? { gestureId: keyRec.gestureId || closingGestureId } : {}),
        ...(isLast ? { gesturePhase: 'end' } : { gesturePhase: 'active' }),
      }, keyRec);
      released.push(env);
    }
    return released;
  }

  return {
    setBinding(nextBinding) {
      const nextLease = safeEpoch(nextBinding.leaseEpoch ?? binding.leaseEpoch);
      const nextTargetKey = nextBinding.targetKey ?? binding.targetKey;
      const nextSubId = nextBinding.subscriptionId ?? binding.subscriptionId;
      const nextEpoch = (nextBinding.epoch ?? binding.epoch) >>> 0;
      const nextGeomRev = (nextBinding.geometryRev ?? binding.geometryRev) >>> 0;
      const previous = binding;
      const sameInput = (nextBinding.bindingRef ?? previous.bindingRef) === previous.bindingRef
        && (nextBinding.runtimeInstance ?? previous.runtimeInstance) === previous.runtimeInstance
        && nextTargetKey === previous.targetKey
        && (previous.bindingRef || (nextSubId === previous.subscriptionId && nextEpoch === previous.epoch));
      binding = {
        ...binding,
        ...nextBinding,
        epoch: nextEpoch,
        geometryRev: nextGeomRev,
        leaseEpoch: nextLease,
      };
      // A video refresh can rotate subscription metadata mid-drag without changing input ownership.
      if (sameInput) {
        for (const held of [...activePointers.values(), ...activeKeys.values()]) {
          if (held.bindingRef !== previous.bindingRef || held.targetKey !== previous.targetKey
              || held.subscriptionId !== previous.subscriptionId || held.epoch !== previous.epoch) continue;
          held.subscriptionId = nextSubId;
          held.epoch = nextEpoch;
          held.geometryRev = nextGeomRev;
          held.leaseEpoch = nextLease;
        }
      }
    },

    setControlState(nextControl) {
      controlState = { ...controlState, ...nextControl };
    },

    getControlState() {
      return { ...controlState };
    },

    setSessionPhase(phase) {
      if ((phase === 'lost' || phase === 'closed' || phase === 'paused') && (activePointers.size > 0 || activeKeys.size > 0)) {
        releaseAllActiveInputs(phase === 'lost' ? 'target_lost' : `stream_${phase}`);
      }
      sessionPhase = phase;
      if (phase === 'lost' || phase === 'closed') {
        activePointers.clear();
        activeKeys.clear();
        activeGestureId = null;
        gestureStartedAtMs = 0;
      }
    },

    setReadOnlyPreview(val) {
      readOnlyPreview = Boolean(val);
    },

    getActiveInputCounts() {
      return { pointers: activePointers.size, keys: activeKeys.size };
    },

    getGestureState() {
      return {
        active: activeGestureId !== null,
        gestureId: activeGestureId,
        startedAtMs: gestureStartedAtMs,
        pointers: activePointers.size,
        keys: activeKeys.size,
      };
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
      const gate = canAcceptInteractiveInput();
      if (!gate.ok) {
        return block(gate.reason);
      }

      // Never optimistically flip controlState.holder = 'human' or fire a separate RPC:
      // stamp `softPreempt: true` atomically on the pointer_down envelope so the
      // backend executes human preempt + DOWN together and maintains the continuous
      // gesture until real UP / CANCEL / window_blur / target switch / stream close.
      const softPreempted = Boolean(gate.preempted);
      const { gestureId, gesturePhase } = ensureGestureStarted();
      const stamped = {
        targetKey: binding.targetKey,
        subscriptionId: binding.subscriptionId,
        bindingRef: binding.bindingRef,
        runtimeInstance: binding.runtimeInstance,
        epoch: binding.epoch,
        geometryRev: binding.geometryRev,
        leaseEpoch: binding.leaseEpoch,
        gestureId,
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
        gestureId,
        gesturePhase,
        nativeX: mapped.nativeX,
        nativeY: mapped.nativeY,
        norm1000X: mapped.norm1000X,
        norm1000Y: mapped.norm1000Y,
      }, stamped);
      return { accepted: true, softPreempt: softPreempted, softPreempted, mapped, envelope };
    },

    handlePointerMove({ pointerId = 1, uiX, uiY, layout, geometry }) {
      const ptr = activePointers.get(pointerId);
      if (!ptr) {
        const mapped = surfacePointToNative(uiX, uiY, layout, geometry);
        return { accepted: false, reason: 'hover_only', mapped };
      }
      if (sessionPhase === 'lost' || sessionPhase === 'closed' || sessionPhase === 'paused' || controlState.emergencyLatched) {
        activePointers.delete(pointerId);
        finishGestureIfIdle(ptr.gestureId);
        return block(sessionPhase === 'lost' ? 'target_lost_frozen' : (controlState.emergencyLatched ? 'emergency_latched' : `session_${sessionPhase}`));
      }
      if (
        ptr.targetKey !== binding.targetKey
        || !isEpochCurrent(binding.epoch, ptr.epoch)
        || ptr.subscriptionId !== binding.subscriptionId
        || (binding.bindingRef && ptr.bindingRef !== binding.bindingRef)
        || (binding.runtimeInstance && ptr.runtimeInstance && ptr.runtimeInstance !== binding.runtimeInstance)
      ) {
        activePointers.delete(pointerId);
        finishGestureIfIdle(ptr.gestureId);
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
        ...(ptr.gestureId ? { gestureId: ptr.gestureId, gesturePhase: 'active' } : {}),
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
      const { gestureId, gesturePhase } = finishGestureIfIdle(ptr.gestureId);
      if (sourceEpoch !== null && !isEpochCurrent(binding.epoch, sourceEpoch)) {
        return block('stale_pointer_epoch');
      }
      if (
        ptr.targetKey !== binding.targetKey
        || !isEpochCurrent(binding.epoch, ptr.epoch)
        || ptr.subscriptionId !== binding.subscriptionId
        || (binding.bindingRef && ptr.bindingRef !== binding.bindingRef)
        || (binding.runtimeInstance && ptr.runtimeInstance && ptr.runtimeInstance !== binding.runtimeInstance)
      ) {
        return block('stale_pointer_epoch');
      }
      if (sessionPhase === 'lost' || sessionPhase === 'closed' || sessionPhase === 'paused' || controlState.emergencyLatched) {
        return block(sessionPhase === 'lost' ? 'target_lost_frozen' : (controlState.emergencyLatched ? 'emergency_latched' : `session_${sessionPhase}`));
      }
      const mapped = surfacePointToNative(uiX, uiY, layout, geometry);
      const envelope = emitEnvelope('pointer_up', {
        pointerId,
        button: ptr.button,
        moveOnRelease: mapped.norm1000X !== ptr.norm1000X || mapped.norm1000Y !== ptr.norm1000Y,
        ...(gestureId ? { gestureId, gesturePhase } : {}),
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
      const { gestureId, gesturePhase } = finishGestureIfIdle(ptr.gestureId);
      const envelope = emitEnvelope('pointer_cancel', {
        pointerId,
        button: ptr.button,
        ...(gestureId ? { gestureId, gesturePhase } : {}),
        nativeX: ptr.nativeX,
        nativeY: ptr.nativeY,
        norm1000X: ptr.norm1000X,
        norm1000Y: ptr.norm1000Y,
        reason,
      }, ptr);
      return { accepted: true, envelope };
    },

    handleWheel({ uiX, uiY, deltaX = 0, deltaY = 0, layout, geometry }) {
      const gate = canAcceptInteractiveInput();
      if (!gate.ok) return block(gate.reason);
      const mapped = surfacePointToNative(uiX, uiY, layout, geometry);
      if (!mapped.inside) return block('outside_surface');
      const softPreempted = Boolean(gate.preempted);
      const gestureId = activeGestureId || `gesture-${++gestureSeq}`;
      const gesturePhase = activeGestureId ? 'active' : 'pulse';
      const envelope = emitEnvelope('wheel', {
        pointerId: 0,
        deltaX,
        deltaY,
        softPreempt: softPreempted,
        gestureId,
        gesturePhase,
        nativeX: mapped.nativeX,
        nativeY: mapped.nativeY,
        norm1000X: mapped.norm1000X,
        norm1000Y: mapped.norm1000Y,
      });
      return { accepted: true, softPreempt: softPreempted, softPreempted, mapped, envelope };
    },

    pulse(action) {
      const gate = canAcceptInteractiveInput();
      if (!gate.ok) return block(gate.reason);
      const envelope = emitEnvelope(action.kind, { ...action, gestureId: activeGestureId || `gesture-${++gestureSeq}`,
        gesturePhase: activeGestureId ? 'active' : 'pulse', softPreempt: gate.preempted });
      return { accepted: true, envelope };
    },

    handleCompositionStart() {
      imeComposing = true;
      return { composing: true };
    },

    handleCompositionEnd(committedText = '') {
      imeComposing = false;
      const text = String(committedText ?? '');
      if (!text) return { accepted: false, reason: 'empty_ime_commit' };
      const gate = canAcceptInteractiveInput();
      if (!gate.ok) return block(gate.reason);
      const softPreempted = Boolean(gate.preempted);
      const gestureId = activeGestureId || `gesture-${++gestureSeq}`;
      const gesturePhase = activeGestureId ? 'active' : 'pulse';
      const envelope = emitEnvelope('type', {
        pointerId: 0,
        text,
        softPreempt: softPreempted,
        gestureId,
        gesturePhase,
      });
      return { accepted: true, softPreempt: softPreempted, softPreempted, envelope };
    },

    handleKeyDown({ key, code = key, modifiers = [], isComposing = false }) {
      if (imeComposing || isComposing || key === 'Process') {
        return { accepted: false, reason: 'ime_composing' };
      }
      if (activeKeys.has(code)) return { accepted: true, repeat: true };
      const gate = canAcceptInteractiveInput();
      if (!gate.ok) return block(gate.reason);
      const softPreempted = Boolean(gate.preempted);
      const { gestureId, gesturePhase } = ensureGestureStarted();
      const stamped = {
        targetKey: binding.targetKey,
        subscriptionId: binding.subscriptionId,
        bindingRef: binding.bindingRef,
        runtimeInstance: binding.runtimeInstance,
        epoch: binding.epoch,
        geometryRev: binding.geometryRev,
        leaseEpoch: binding.leaseEpoch,
        gestureId,
        key,
      };
      activeKeys.set(code, stamped);
      const envelope = emitEnvelope('key_down', {
        pointerId: 0,
        key,
        code,
        modifiers,
        softPreempt: softPreempted,
        gestureId,
        gesturePhase,
      }, stamped);
      return { accepted: true, softPreempt: softPreempted, softPreempted, envelope };
    },

    handleKeyUp({ key, code = key, isComposing = false }) {
      if (imeComposing || isComposing || key === 'Process') {
        return { accepted: false, reason: 'ime_composing' };
      }
      const keyRec = activeKeys.get(code);
      activeKeys.delete(code);
      if (!keyRec) return block('no_matching_key_down');
      const { gestureId, gesturePhase } = finishGestureIfIdle(keyRec.gestureId);
      if (
        keyRec.targetKey !== binding.targetKey
        || !isEpochCurrent(binding.epoch, keyRec.epoch)
        || keyRec.subscriptionId !== binding.subscriptionId
        || (binding.bindingRef && keyRec.bindingRef !== binding.bindingRef)
        || (binding.runtimeInstance && keyRec.runtimeInstance && keyRec.runtimeInstance !== binding.runtimeInstance)
      ) {
        return block('stale_key_epoch');
      }
      if (sessionPhase === 'lost' || sessionPhase === 'closed' || sessionPhase === 'paused' || controlState.emergencyLatched) {
        return block(sessionPhase === 'lost' ? 'target_lost_frozen' : (controlState.emergencyLatched ? 'emergency_latched' : `session_${sessionPhase}`));
      }
      const envelope = emitEnvelope('key_up', {
        pointerId: 0,
        key: keyRec.key,
        code,
        ...(gestureId ? { gestureId, gesturePhase } : {}),
      }, keyRec);
      return { accepted: true, envelope };
    },
  };
}

/**
 * Bounded ACK-paced coalescing queue for `stream: 'input'`.
 *
 * Rules (§5.4.1):
 *   - Coalescing happens strictly BEFORE stream `seq` assignment.
 *   - Only adjacent `pointer_move` envelopes with matching `(bindingRef, targetId, pointerId, button)`
 *     collapse into the latest coordinates; adjacent `wheel` envelopes at the same anchor accumulate deltas.
 *   - Any edge event (`pointer_down`, `pointer_up`, `pointer_cancel`, `key_down`, `key_up`, `type`)
 *     never coalesces and preserves ordering after any preceding coalesced move/wheel.
 */
export function createCoalescingInputQueue({
  send,
  maxInFlight = 4,
} = {}) {
  const pending = [];
  const inFlight = new Map();
  let streamSeq = 0;
  let sentCount = 0;
  let coalescedCount = 0;

  function isMoveCoalescable(prev, next) {
    return prev.kind === 'pointer_move'
      && next.kind === 'pointer_move'
      && (prev.bindingRef || '') === (next.bindingRef || '')
      && prev.gestureId === next.gestureId
      && prev.targetId === next.targetId
      && (prev.pointerId ?? 0) === (next.pointerId ?? 0)
      && (prev.button || 'left') === (next.button || 'left');
  }

  function isWheelCoalescable(prev, next) {
    return prev.kind === 'wheel'
      && next.kind === 'wheel'
      && (prev.bindingRef || '') === (next.bindingRef || '')
      && prev.targetId === next.targetId
      && prev.norm1000X === next.norm1000X
      && prev.norm1000Y === next.norm1000Y;
  }

  function pump() {
    while (inFlight.size < maxInFlight && pending.length > 0) {
      const env = pending.shift();
      const seq = ++streamSeq;
      const stamped = { ...env, streamSeq: seq };
      inFlight.set(seq, stamped);
      sentCount += 1;
      const res = send(stamped, seq);
      if (res && res.ok === false) {
        inFlight.delete(seq);
      }
    }
  }

  return {
    enqueue(envelope) {
      if (!envelope || typeof envelope !== 'object') return;
      const tail = pending[pending.length - 1];
      if (tail && isMoveCoalescable(tail, envelope)) {
        pending[pending.length - 1] = { ...envelope };
        coalescedCount += 1;
      } else if (tail && isWheelCoalescable(tail, envelope)) {
        pending[pending.length - 1] = {
          ...tail,
          deltaX: (Number(tail.deltaX) || 0) + (Number(envelope.deltaX) || 0),
          deltaY: (Number(tail.deltaY) || 0) + (Number(envelope.deltaY) || 0),
        };
        coalescedCount += 1;
      } else {
        pending.push({ ...envelope });
      }
      pump();
    },

    handleAck(ack) {
      const seq = Number(ack?.seq);
      if (Number.isSafeInteger(seq) && inFlight.has(seq) && inFlight.get(seq).bindingRef === ack.bindingRef) {
        const original = inFlight.get(seq);
        inFlight.delete(seq);
        pump();
        return original;
      }
      pump();
      return null;
    },

    reset() {
      pending.length = 0;
      inFlight.clear();
    },

    getStats() {
      return {
        sentCount,
        coalescedCount,
        inFlight: inFlight.size,
        pendingCount: pending.length,
        lastSeq: streamSeq,
      };
    },
  };
}
