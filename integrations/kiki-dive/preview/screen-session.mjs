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
  safeEpoch,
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
  let bindingRef = '';
  let runtimeInstance = '';
  let connectionGeneration = 0;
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
  const excludedCodecs = new Set();
  let lastOffer = {};
  let statsAt = 0;
  let prevDrops = 0;
  let latestArrival = 0;

  function snapshot() {
    return {
      phase,
      subscriptionId,
      bindingRef,
      runtimeInstance,
      connectionGeneration,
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
      excludedCodecs: Array.from(excludedCodecs),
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
      bindingRef,
      runtimeInstance,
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
      // Ignore stale bound OR ready for a superseded target (§5.5 A->B->A guard)
      if (targetKey && incomingTarget && incomingTarget !== targetKey) {
        return;
      }
      const nextEpoch = (Number(msg.epoch) || 0) >>> 0;
      const sameBinding = bindingRef && bindingRef === msg.bindingRef;
      const continuing = sameBinding && (phase === 'streaming' || phase === 'degraded');
      if (bindingRef && !sameBinding) inputRouter?.beginTargetSwitch();
      if (!continuing) setPhase('connecting');
      statsAt = now();
      prevDrops = frameSink?.getStats?.().droppedFrames || 0;
      if (msg.subscriptionId) subscriptionId = String(msg.subscriptionId);
      if (msg.bindingRef) bindingRef = String(msg.bindingRef);
      if (msg.runtimeInstance || msg.runtime_instance) {
        runtimeInstance = String(msg.runtimeInstance || msg.runtime_instance);
      }
      if (msg.connectionGeneration !== undefined || msg.connection_generation !== undefined) {
        connectionGeneration = safeEpoch(msg.connectionGeneration ?? msg.connection_generation);
      }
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
      awaitingFirstFrame = !continuing;

      reassembler.reset(epoch);
      frameSink?.resetForTargetSwitch(epoch, { clearDisplay: !sameBinding && msg.type === 'bound' });
      frameSink?.setCodecMetadata({
        codec: actualCodec,
        reason: degradedReason,
        width: geometry?.source_px?.[0] ?? geometry?.sourceWidth ?? 0,
        height: geometry?.source_px?.[1] ?? geometry?.sourceHeight ?? 0,
        rotation: geometry?.rotation ?? 0,
      });
      // Derive soft-takeover policy strictly from authoritative control policy, never target prefix
      const supportsSoft = Boolean(msg.control?.policy?.last_actor_wins);
      syncRouterBinding(sameBinding && !msg.control ? {} : {
        leaseEpoch: msg.control?.epoch ?? 0,
        supportsSoftTakeover: supportsSoft,
      });
      if (msg.control) {
        inputRouter?.setControlState({
          holder: msg.control.holder || 'free',
          kind: msg.control.kind || 'soft',
          ...(msg.control.emergencyLatched !== undefined ? { emergencyLatched: msg.control.emergencyLatched } : {}),
        });
      }
      if (!pausedByUser) {
        activeStreamHandle?.sendControl?.(createClientReady(epoch));
      }
      emitState();
      return;
    }

    if (msg.type === 'runtimeRestarted' || msg.type === 'scopeRevoked') {
      bindingRef = '';
      enterLost(msg.type === 'runtimeRestarted' ? 'runtime_restarted' : (msg.reason || 'scope_revoked'));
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
    latestArrival = startMs;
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
    const expectedBinding = bindingRef;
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
    if (token !== openToken || expectedBinding !== bindingRef || !isEpochCurrent(epoch, expectedEpochAtStart)) {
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

    reportPresentation(info, visibleEdge) {
      const t = now();
      if (!bindingRef || awaitingFirstFrame || t - statsAt < 1000) return;
      const stats = frameSink.getStats();
      if (stats.token !== info.token) return;
      activeStreamHandle?.sendControl?.({ type: 'clientStats', bindingRef, seq: info.seq, visibleEdge,
        dropped: stats.droppedFrames - prevDrops, queueDepth: stats.decodeQueueSize,
        fps: stats.arrivedFps, presentMs: Math.max(0, t - latestArrival) });
      statsAt = t;
      prevDrops = stats.droppedFrames;
    },

    notifyFramePresented(info = {}) {
      if (phase === 'lost' || phase === 'closed' || phase === 'paused') return;
      if (info.epoch !== undefined && !isEpochCurrent(epoch, info.epoch)) return;
      if (awaitingFirstFrame || phase === 'connecting') {
        awaitingFirstFrame = false;
        setPhase(degradedReason ? 'degraded' : 'streaming');
      }
    },

    async open(nextTargetKey, offerOptions = {}) {
      if (targetKey !== nextTargetKey) excludedCodecs.clear();
      lastOffer = offerOptions;
      const token = ++openToken;
      opening = true;
      inputRouter?.beginTargetSwitch();
      if (activeStreamHandle) {
        try { activeStreamHandle.close(); } catch {}
        activeStreamHandle = null;
      }

      targetKey = nextTargetKey;
      bindingRef = '';
      selectionRev = (selectionRev + 1) >>> 0;
      epoch = (epoch + 1) >>> 0;
      lostReason = null;
      lostSinceMs = null;
      awaitingFirstFrame = true;
      reassembler.reset(epoch);
      frameSink?.resetForTargetSwitch(epoch, { clearDisplay: true });
      setPhase(pausedByUser ? 'paused' : 'connecting');

      const baseOffer = createOpenOffer({ targetId: nextTargetKey, ...offerOptions });
      const filteredOffers = excludedCodecs.size > 0 && Array.isArray(baseOffer.offers)
        ? baseOffer.offers.filter((c) => !excludedCodecs.has(c))
        : baseOffer.offers;
      const offer = {
        ...baseOffer,
        offers: filteredOffers && filteredOffers.length > 0 ? filteredOffers : ['jpeg', 'png'],
      };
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
      // §5.5: In-place bind is disabled in v1 to eliminate A->B->A cross-talk.
      // Freeze inputs, increment openToken/selectionRev, close old stream, clear decoder/canvas,
      // and open a fresh stream with explicit targetId.
      return this.open(nextTargetKey, offerOptions);
    },

    handleCodecFailed(codec) {
      if (!codec) return;
      excludedCodecs.add(String(codec));
      if (targetKey && !pausedByUser && phase !== 'closed') {
        void this.open(targetKey, lastOffer);
      }
    },

    requestKeyframe(reason = 'manual_refresh') {
      activeStreamHandle?.sendControl?.(createRequestKeyframe(epoch, reason));
    },

    setPaused(paused) {
      pausedByUser = Boolean(paused);
      if (phase === 'lost' || phase === 'closed') return;
      if (!activeStreamHandle && !opening) {
        if (pausedByUser) {
          inputRouter?.releaseAllActiveInputs?.('stream_paused');
          setPhase('paused');
        } else {
          setPhase('idle');
        }
        return;
      }
      if (pausedByUser) {
        // §5.3: When hiding, stop upstream video, release pressed inputs, and require a fresh
        // Ready + real presented frame on resume (never resurrect old streaming state).
        bindingRef = '';
        awaitingFirstFrame = true;
        inputRouter?.releaseAllActiveInputs?.('stream_paused');
        frameSink?.invalidateInFlight?.();
        activeStreamHandle?.sendControl?.(createPauseControl(true));
        setPhase('paused');
      } else {
        awaitingFirstFrame = true;
        setPhase('connecting');
        activeStreamHandle?.sendControl?.(createPauseControl(false));
      }
    },

    freezeSelection() {
      this.close();
      selectionRev++;
      bindingRef = '';
      awaitingFirstFrame = true;
      frameSink?.resetForTargetSwitch(epoch, { clearDisplay: true });
      setPhase('connecting');
    },

    close() {
      openToken += 1;
      opening = false;
      inputRouter?.beginTargetSwitch();
      bindingRef = '';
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
