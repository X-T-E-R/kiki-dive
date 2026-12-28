/**
 * Unified Dive Preview ScreenSession FSM.
 *
 * Orchestrates:
 *   - Subscription lifecycle (`idle -> connecting -> streaming -> paused|degraded|lost|closed`)
 *   - Safe target switch: release old input on OLD target -> reset FrameSink & Reassembler ->
 *     converge on authoritative server `bound` / `ready` epoch -> re-enable input ONLY after
 *     a genuine decoded frame is presented for the active `(openToken, epoch)`.
 *   - Strict async guard: stale ImageBitmap / Deflate / VideoDecoder completions after `lost`
 *     or after switching subscriptions can NEVER resurrect `streaming` or overwrite pixels.
 *   - Per-target takeover event filtering (A's takeover event never alters B's router state).
 *   - Full compatibility with legacy `frameMeta` / `streamError` / `nudgeFrame` and `v1`/`epoch-u32-v2`.
 */

import {
  FragmentReassembler,
  createBindRequest,
  createClientReady,
  createOpenOffer,
  createPauseControl,
  createRequestKeyframe,
  decodeControlMessage,
  decodeLegacyDiveFrame,
  decodeMediaFrameV2,
  isEpochCurrent,
} from './wire-v2.mjs';

export function createScreenSession({
  transport,
  frameSink,
  inputRouter,
  onStateChange = null,
  onTakeoverEvent = null,
  onLostEvent = null,
  onExternalSelect = null,
  maxFrameBytes = 0,
  now = () => Date.now(),
} = {}) {
  const reassembler = new FragmentReassembler({ maxFrameBytes });

  let phase = 'idle';
  let subscriptionId = '';
  let targetKey = '';
  let generation = 0;
  let epoch = 0;
  let geometryRev = 0;
  let selectionRev = 0;
  let geometry = null;
  let actualCodec = 'none';
  let headerFormat = 'auto';
  let degradedReason = null;
  let lostReason = null;
  let lostSinceMs = null;
  let lastSeq = 0;
  let slowFrames = 0;
  let bufferedBytes = 0;
  let awaitingFirstFrame = true;
  let activeStreamHandle = null;
  let openToken = 0;
  let opening = false;
  let pausedByUser = false;

  function snapshot() {
    return {
      phase,
      subscriptionId,
      targetKey,
      generation,
      epoch,
      geometryRev,
      selectionRev,
      geometry,
      actualCodec,
      headerFormat,
      degradedReason,
      lostReason,
      lostSinceMs,
      lastSeq,
      slowFrames,
      bufferedBytes,
      awaitingFirstFrame,
      hasActiveStream: Boolean(activeStreamHandle),
      opening: Boolean(opening),
      pausedByUser: Boolean(pausedByUser),
    };
  }

  function emitState() {
    if (typeof onStateChange === 'function') {
      onStateChange(snapshot());
    }
  }

  function syncRouterBinding(targetMeta = {}) {
    inputRouter?.setBinding({
      subscriptionId,
      targetKey,
      epoch,
      geometryRev,
      ...(targetMeta.leaseEpoch !== undefined ? { leaseEpoch: targetMeta.leaseEpoch } : {}),
      ...(targetMeta.supportsSoftTakeover !== undefined ? { supportsSoftTakeover: targetMeta.supportsSoftTakeover } : {}),
    });
  }

  function setPhase(nextPhase) {
    phase = nextPhase;
    inputRouter?.setSessionPhase(nextPhase);
    emitState();
  }

  function enterLost(reason, { lostAtMs = null, seq = null } = {}) {
    lostReason = reason || 'target_disconnected';
    lostSinceMs = lostAtMs || now();
    if (Number.isInteger(seq)) lastSeq = seq >>> 0;
    // Invalidate all in-flight async decoders/bitmaps so old callbacks cannot resurrect input
    frameSink?.invalidateInFlight?.();
    setPhase('lost');
    if (typeof onLostEvent === 'function') {
      onLostEvent({ targetKey, epoch, reason: lostReason, lostSinceMs, lastSeq });
    }
  }

  function handleControlPayload(raw, token) {
    if (token !== undefined && token !== openToken) return;
    const decoded = decodeControlMessage(raw);
    if (!decoded.ok) return;
    const msg = decoded.message;

    if (msg.type === 'ready' || msg.type === 'bound') {
      const incomingTarget = msg.targetKey || msg.targetId || targetKey;
      // Ignore stale bound/ready for a superseded target
      if (msg.type === 'bound' && targetKey && incomingTarget && incomingTarget !== targetKey) {
        return;
      }
      const nextEpoch = (Number(msg.epoch) || 0) >>> 0;
      if (msg.subscriptionId) subscriptionId = String(msg.subscriptionId);
      if (incomingTarget) targetKey = String(incomingTarget);
      if (Number.isInteger(msg.generation)) generation = msg.generation;
      if (msg.headerFormat) headerFormat = msg.headerFormat;
      epoch = nextEpoch;
      geometryRev = (Number(msg.geometry?.rev ?? msg.geometryRev ?? 1)) >>> 0;
      if (msg.geometry) geometry = msg.geometry;
      if (msg.actualCodec) actualCodec = msg.actualCodec;
      degradedReason = msg.reason || null;
      lostReason = null;
      lostSinceMs = null;
      awaitingFirstFrame = true;

      reassembler.reset(epoch);
      frameSink?.resetForTargetSwitch(epoch, { clearDisplay: msg.type === 'bound' });
      frameSink?.setCodecMetadata({
        codec: actualCodec,
        reason: degradedReason,
        width: geometry?.source_px?.[0] ?? geometry?.sourceWidth ?? 0,
        height: geometry?.source_px?.[1] ?? geometry?.sourceHeight ?? 0,
        rotation: geometry?.rotation ?? 0,
      });
      // Derive soft-takeover policy strictly from authoritative control policy, never target prefix
      const supportsSoft = Boolean(msg.control?.policy?.last_actor_wins);
      syncRouterBinding({
        leaseEpoch: msg.control?.epoch ?? 0,
        supportsSoftTakeover: supportsSoft,
      });
      if (msg.control) {
        inputRouter?.setControlState({
          holder: msg.control.holder || 'free',
          kind: msg.control.kind || 'soft',
          emergencyLatched: Boolean(msg.control.emergencyLatched),
        });
      }
      if (!pausedByUser) {
        activeStreamHandle?.sendControl?.(createClientReady(epoch));
      }
      emitState();
      return;
    }

    if (msg.type === 'meta') {
      if (msg.epoch !== undefined && !isEpochCurrent(epoch, msg.epoch)) return;
      if (Number.isInteger(msg.geometryRev)) geometryRev = msg.geometryRev >>> 0;
      const srcW = msg.sourcePx?.[0] ?? msg.width ?? geometry?.source_px?.[0] ?? 0;
      const srcH = msg.sourcePx?.[1] ?? msg.height ?? geometry?.source_px?.[1] ?? 0;
      const rot = msg.rotation ?? geometry?.rotation ?? 0;
      geometry = {
        ...(geometry || {}),
        rev: geometryRev,
        source_px: [srcW, srcH],
        sourceWidth: srcW,
        sourceHeight: srcH,
        contentRect: msg.contentRect || geometry?.contentRect || { x: 0, y: 0, width: srcW, height: srcH },
        rotation: rot,
      };
      if (msg.actualCodec) actualCodec = msg.actualCodec;
      if (msg.degradedReason !== undefined) degradedReason = msg.degradedReason;
      syncRouterBinding();
      frameSink?.setCodecMetadata({ codec: actualCodec, reason: degradedReason, width: srcW, height: srcH, rotation: rot });
      emitState();
      return;
    }

    // Transitional legacy `frameMeta` from `dive-service.mjs`
    if (msg.type === 'frameMeta') {
      if (msg.targetId && targetKey && msg.targetId !== targetKey) return;
      if (msg.epoch !== undefined && headerFormat === 'epoch-u32-v2' && !isEpochCurrent(epoch, msg.epoch)) return;
      const logicalW = msg.logicalSize?.width || msg.imageSize?.width || 0;
      const logicalH = msg.logicalSize?.height || msg.imageSize?.height || 0;
      if (logicalW > 0 && logicalH > 0) {
        geometry = {
          ...(geometry || {}),
          rev: geometryRev || 1,
          source_px: [logicalW, logicalH],
          sourceWidth: logicalW,
          sourceHeight: logicalH,
          contentRect: { x: 0, y: 0, width: logicalW, height: logicalH },
          rotation: geometry?.rotation || 0,
        };
      }
      if (msg.mimeType === 'image/jpeg') actualCodec = 'jpeg';
      else if (msg.mimeType === 'image/png') actualCodec = 'png';
      if (typeof msg.takeoverActive === 'boolean') {
        inputRouter?.setControlState({
          holder: msg.takeoverActive ? 'human' : 'free',
          kind: msg.takeoverActive ? 'manual_lock' : 'soft',
        });
      }
      syncRouterBinding();
      frameSink?.setCodecMetadata({ codec: actualCodec, width: logicalW, height: logicalH });
      emitState();
      return;
    }

    if (msg.type === 'streamError') {
      if (msg.targetId && targetKey && msg.targetId !== targetKey) return;
      if (msg.epoch !== undefined && headerFormat === 'epoch-u32-v2' && !isEpochCurrent(epoch, msg.epoch)) return;
      enterLost(msg.message || msg.code || 'stream_error');
      return;
    }

    if (msg.type === 'lost') {
      if (msg.targetKey && targetKey && msg.targetKey !== targetKey) return;
      if (msg.epoch !== undefined && !isEpochCurrent(epoch, msg.epoch)) return;
      enterLost(msg.reason || 'target_disconnected', { lostAtMs: msg.lostAtMs, seq: msg.lastSeq });
      return;
    }

    if (msg.type === 'takeover' || msg.type === 'stateChanged') {
      const eventTarget = msg.targetKey || msg.targetId || null;
      const matchesCurrent = !eventTarget || eventTarget === targetKey;
      if (typeof msg.emergencyLatched === 'boolean') {
        inputRouter?.setControlState({ emergencyLatched: msg.emergencyLatched });
      }
      if (matchesCurrent) {
        if (msg.control) {
          inputRouter?.setControlState({
            holder: msg.control.holder || 'free',
            kind: msg.control.kind || 'soft',
            ...(msg.control.emergencyLatched !== undefined ? { emergencyLatched: Boolean(msg.control.emergencyLatched) } : {}),
          });
          syncRouterBinding({
            leaseEpoch: msg.control.epoch ?? 0,
            ...(msg.control.policy ? { supportsSoftTakeover: Boolean(msg.control.policy.last_actor_wins) } : {}),
          });
        } else if (typeof msg.holder === 'string') {
          inputRouter?.setControlState({
            holder: msg.holder,
            kind: msg.kind || 'soft',
            ...(msg.emergencyLatched !== undefined ? { emergencyLatched: Boolean(msg.emergencyLatched) } : {}),
          });
          if (msg.epoch !== undefined) {
            syncRouterBinding({ leaseEpoch: msg.epoch });
          }
        } else if (typeof msg.takeoverActive === 'boolean') {
          inputRouter?.setControlState({
            holder: msg.takeoverActive ? 'human' : 'free',
            kind: msg.takeoverKind || (msg.takeoverActive ? 'manual_lock' : 'soft'),
          });
        }
      }
      if (typeof onTakeoverEvent === 'function') {
        onTakeoverEvent(msg);
      }
      emitState();
      return;
    }

    if (msg.type === 'selected') {
      const nextSelected = msg.selectedTargetId || msg.targetKey || msg.targetId || null;
      if (nextSelected && typeof onExternalSelect === 'function') {
        onExternalSelect(nextSelected);
      }
      return;
    }

    if (msg.type === 'closed') {
      frameSink?.invalidateInFlight?.();
      setPhase('closed');
    }
  }

  async function handleBinaryPayload(rawBytes, token) {
    if (token !== openToken) return;
    if (phase === 'lost' || phase === 'closed' || phase === 'paused') return;

    const startMs = now();
    let frame = null;
    const v2 = decodeMediaFrameV2(rawBytes);
    if (v2.ok) {
      const assembled = reassembler.push(v2);
      if (assembled.status !== 'complete') return;
      frame = assembled;
    } else {
      const legacy = decodeLegacyDiveFrame(rawBytes, { headerFormat: headerFormat === 'dive.screen.v2' ? 'auto' : headerFormat });
      if (!legacy) return;
      frame = legacy;
    }

    // Validate epoch BEFORE updating geometry or invoking decoder!
    const hasFrameEpoch = frame.header.hasEpoch !== false && frame.header.epoch !== null;
    if (hasFrameEpoch && !isEpochCurrent(epoch, frame.header.epoch)) {
      return;
    }
    const expectedEpochAtStart = epoch;

    if (frame.legacy && frame.width && frame.height && (!geometry || geometry.sourceWidth !== frame.width || geometry.sourceHeight !== frame.height)) {
      geometry = {
        ...(geometry || {}),
        rev: geometryRev || 1,
        source_px: [frame.width, frame.height],
        sourceWidth: frame.width,
        sourceHeight: frame.height,
        contentRect: { x: 0, y: 0, width: frame.width, height: frame.height },
        rotation: geometry?.rotation || 0,
      };
    }

    lastSeq = frame.header.seq >>> 0;
    if (frame.header.geometryRev && frame.header.geometryRev !== geometryRev) {
      geometryRev = frame.header.geometryRev >>> 0;
      syncRouterBinding();
    }

    const res = await frameSink?.pushFrame(frame);

    // Re-verify (token, epoch, phase) AFTER async decode before touching state!
    if (token !== openToken || !isEpochCurrent(epoch, expectedEpochAtStart)) {
      return;
    }
    if (phase === 'lost' || phase === 'closed' || phase === 'paused') {
      return;
    }

    const decodeMs = now() - startMs;
    if (decodeMs > 45) slowFrames += 1;

    // Only transition to `streaming` when a genuine decoded frame was ACTUALLY presented
    if (res?.presented === true && (awaitingFirstFrame || phase === 'connecting')) {
      awaitingFirstFrame = false;
      setPhase(degradedReason ? 'degraded' : 'streaming');
    }
  }

  return {
    getState: snapshot,

    notifyFramePresented(info = {}) {
      if (phase === 'lost' || phase === 'closed' || phase === 'paused') return;
      if (info.epoch !== undefined && !isEpochCurrent(epoch, info.epoch)) return;
      if (awaitingFirstFrame || phase === 'connecting') {
        awaitingFirstFrame = false;
        setPhase(degradedReason ? 'degraded' : 'streaming');
      }
    },

    async open(nextTargetKey, offerOptions = {}) {
      const token = ++openToken;
      opening = true;
      inputRouter?.beginTargetSwitch();
      if (activeStreamHandle) {
        try { activeStreamHandle.close(); } catch {}
        activeStreamHandle = null;
      }

      targetKey = nextTargetKey;
      selectionRev = (selectionRev + 1) >>> 0;
      epoch = (epoch + 1) >>> 0;
      lostReason = null;
      lostSinceMs = null;
      awaitingFirstFrame = true;
      reassembler.reset(epoch);
      frameSink?.resetForTargetSwitch(epoch, { clearDisplay: true });
      setPhase(pausedByUser ? 'paused' : 'connecting');

      const offer = createOpenOffer({ targetId: nextTargetKey, ...offerOptions });
      try {
        const handle = await transport.openScreenStream(offer, {
          onControl: (msg) => {
            if (token !== openToken) return;
            handleControlPayload(msg, token);
          },
          onBinary: (buf) => {
            if (token !== openToken) return;
            void handleBinaryPayload(buf, token);
          },
          onClose: (reason) => {
            if (token !== openToken) return;
            activeStreamHandle = null;
            if (phase !== 'lost' && phase !== 'closed') {
              enterLost(reason || 'stream_closed');
            }
          },
        });
        if (token !== openToken) {
          handle?.close?.();
          return snapshot();
        }
        opening = false;
        activeStreamHandle = handle;
        if (handle?.headerFormat) headerFormat = handle.headerFormat;
        if (handle?.initialReady) {
          handleControlPayload({ type: 'ready', ...handle.initialReady }, token);
        }
        if (pausedByUser) {
          activeStreamHandle?.sendControl?.(createPauseControl(true));
        }
        emitState();
        return snapshot();
      } catch (err) {
        if (token !== openToken) return snapshot();
        opening = false;
        enterLost(err?.message || 'open_stream_failed');
        return snapshot();
      }
    },

    async switchTarget(nextTargetKey, offerOptions = {}) {
      // Freeze & release old inputs on the OLD target BEFORE mutating targetKey/epoch
      inputRouter?.beginTargetSwitch();
      const nextEpoch = (epoch + 1) >>> 0;
      selectionRev = (selectionRev + 1) >>> 0;
      targetKey = nextTargetKey;
      epoch = nextEpoch;
      awaitingFirstFrame = true;
      lostReason = null;
      lostSinceMs = null;
      reassembler.reset(nextEpoch);
      frameSink?.resetForTargetSwitch(nextEpoch, { clearDisplay: true });
      setPhase(pausedByUser ? 'paused' : 'connecting');

      if (activeStreamHandle?.supportsInPlaceBind) {
        // Send exact expectedEpoch so legacy dive-service and v2 servers converge on identical epoch!
        const res = activeStreamHandle.sendControl(createBindRequest(nextTargetKey, selectionRev, nextEpoch));
        if (res && res.ok === false) {
          return this.open(nextTargetKey, offerOptions);
        }
        return snapshot();
      }
      return this.open(nextTargetKey, offerOptions);
    },

    requestKeyframe(reason = 'manual_refresh') {
      activeStreamHandle?.sendControl?.(createRequestKeyframe(epoch, reason));
    },

    setPaused(paused) {
      pausedByUser = Boolean(paused);
      if (phase === 'lost' || phase === 'closed') return;
      if (!activeStreamHandle && !opening) {
        // No live subscription exists yet: do not fabricate `connecting` on resume,
        // and stay `idle` so callers can tell a real subscription still needs `open()`.
        if (pausedByUser) {
          inputRouter?.releaseAllActiveInputs?.('stream_paused');
          setPhase('paused');
        } else {
          setPhase('idle');
        }
        return;
      }
      activeStreamHandle?.sendControl?.(createPauseControl(pausedByUser));
      if (pausedByUser) {
        inputRouter?.releaseAllActiveInputs?.('stream_paused');
        setPhase('paused');
      } else {
        setPhase(awaitingFirstFrame ? 'connecting' : (degradedReason ? 'degraded' : 'streaming'));
        if (awaitingFirstFrame) {
          activeStreamHandle?.sendControl?.(createRequestKeyframe(epoch, 'resume'));
        }
      }
    },

    close() {
      openToken += 1;
      opening = false;
      inputRouter?.beginTargetSwitch();
      frameSink?.invalidateInFlight?.();
      if (activeStreamHandle) {
        try { activeStreamHandle.close(); } catch {}
        activeStreamHandle = null;
      }
      reassembler.reset(null);
      setPhase('closed');
    },
  };
}
