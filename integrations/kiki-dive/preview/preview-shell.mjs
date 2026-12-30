/**
 * Unified Dive Preview Composition Root (`PreviewShell`).
 *
 * Composes the 7 orthogonal production modules cleanly:
 *   1. wire-v2.mjs        — dive.screen.v2 32B BE & legacy 16B framing & control codecs
 *   2. frame-sink.mjs     — H.264 WebCodecs / rect-v1 / JPEG / PNG render pipeline
 *   3. input-router.mjs   — reversible coordinate mapping, epoch/target stamping & soft preempt
 *   4. screen-session.mjs — subscription FSM & safe target switching
 *   5. target-picker.mjs  — grouped device catalog, UU candidate bind & zero-persist auth forms
 *   6. control-badge.mjs  — holder/kind/E-Stop badge & capability-driven contextual strip
 *   7. transport.mjs      — Kiki panel RPC (`kiki.panel.v1`) & MessageChannel stream
 *
 * Production purity:
 *   - Zero embedded mock harness or automatic standalone fake catalog fallback.
 *   - Zero duplicate legacy->snapshot mapper (consumes authoritative `res.snapshot` from service).
 *   - Zero optimistic E-Stop latch or optimistic soft-takeover UI flips before backend confirms.
 */

import { createControlBadgeController } from './control-badge.mjs';
import { createFrameSink } from './frame-sink.mjs';
import {
  computeProportionalStageLayout,
  createCoalescingInputQueue,
  createInputRouter,
  nativePointToSurface,
  surfacePointToNative,
} from './input-router.mjs';
import { createScreenSession } from './screen-session.mjs';
import { classifyTargetGroup, createTargetPicker, describeTargetProtocolBadge } from './target-picker.mjs';
import { createKikiPanelTransport } from './transport.mjs';

function buildGridSvg(svgEl) {
  if (!svgEl) return;
  svgEl.replaceChildren();
  const ns = 'http://www.w3.org/2000/svg';
  for (let i = 100; i <= 900; i += 100) {
    const isMid = i === 500;
    const underStroke = isMid ? 'rgba(255,255,255,0.65)' : 'rgba(255,255,255,0.38)';
    const mainStroke = isMid ? 'rgba(31,110,92,0.85)' : 'rgba(31,110,92,0.52)';
    const wUnder = isMid ? '3.0' : '2.0';
    const wMain = isMid ? '1.6' : '1.0';

    for (const [stroke, width] of [[underStroke, wUnder], [mainStroke, wMain]]) {
      const vLine = document.createElementNS(ns, 'line');
      vLine.setAttribute('x1', String(i));
      vLine.setAttribute('y1', '0');
      vLine.setAttribute('x2', String(i));
      vLine.setAttribute('y2', '1000');
      vLine.setAttribute('stroke', stroke);
      vLine.setAttribute('stroke-width', width);
      svgEl.appendChild(vLine);

      const hLine = document.createElementNS(ns, 'line');
      hLine.setAttribute('x1', '0');
      hLine.setAttribute('y1', String(i));
      hLine.setAttribute('x2', '1000');
      hLine.setAttribute('y2', String(i));
      hLine.setAttribute('stroke', stroke);
      hLine.setAttribute('stroke-width', width);
      svgEl.appendChild(hLine);
    }

    const xLabel = document.createElementNS(ns, 'text');
    xLabel.setAttribute('x', String(i + 4));
    xLabel.setAttribute('y', '16');
    xLabel.setAttribute('fill', '#ffffff');
    xLabel.setAttribute('stroke', 'rgba(24,24,22,0.75)');
    xLabel.setAttribute('stroke-width', '2.5');
    xLabel.setAttribute('paint-order', 'stroke');
    xLabel.setAttribute('font-size', '13');
    xLabel.setAttribute('font-family', 'monospace');
    xLabel.textContent = String(i);
    svgEl.appendChild(xLabel);

    const yLabel = document.createElementNS(ns, 'text');
    yLabel.setAttribute('x', '5');
    yLabel.setAttribute('y', String(i - 4));
    yLabel.setAttribute('fill', '#ffffff');
    yLabel.setAttribute('stroke', 'rgba(24,24,22,0.75)');
    yLabel.setAttribute('stroke-width', '2.5');
    yLabel.setAttribute('paint-order', 'stroke');
    yLabel.setAttribute('font-size', '13');
    yLabel.setAttribute('font-family', 'monospace');
    yLabel.textContent = String(i);
    svgEl.appendChild(yLabel);
  }
}

function normalizeWheelDelta(ev) {
  const modeScale = ev.deltaMode === 1 ? 16 : (ev.deltaMode === 2 ? 400 : 1);
  return {
    deltaX: (Number(ev.deltaX) || 0) * modeScale / 100,
    deltaY: (Number(ev.deltaY) || 0) * modeScale / 100,
  };
}

export function mountDivePreviewShell(rootEl, options = {}) {
  const params = typeof location !== 'undefined' ? new URLSearchParams(location.search) : new URLSearchParams();
  const initialLocale = options.locale || params.get('lang') || (typeof navigator !== 'undefined' && navigator.language?.startsWith('zh') ? 'zh-CN' : 'en');
  let locale = initialLocale;
  const isZh = () => String(locale).toLowerCase().startsWith('zh');

  const initialTheme = options.theme || params.get('theme');
  if (initialTheme === 'dark' || initialTheme === 'light') {
    document.documentElement.setAttribute('data-theme', initialTheme);
  }

  let pickerOpen = Boolean(options.pickerOpen ?? (params.get('picker') === '1'));
  let gridVisible = Boolean(options.gridVisible ?? (params.get('grid') === '1'));
  let traceVisible = Boolean(options.traceVisible ?? (params.get('trace') !== '0'));
  let liveEnabled = options.liveEnabled !== false;
  let panelVisible = true;
  let emergencyLatched = false;
  let emergencyUnconfirmed = false;
  let runtimeCapabilities = {
    emergencyStop: false,
    lifecycle: false,
    windowRescue: false,
    watch: false,
  };
  let standaloneNotice = null;
  let actionNotice = null; // null | { kind: 'select' | 'takeover' | 'state' | 'estop' | 'input', targetKey?: string, code?: string, message: string, cleanupPending?: boolean, retryAction?: () => void }
  let activeLayout = { offsetX: 0, offsetY: 0, width: 640, height: 360, scale: 1, rotation: 0 };
  let contextBarState = { signature: null, buttons: [], textInput: null, sendBtn: null };
  let catalogStreamHandle = null;
  let inputStreamHandle = null;
  let aiTraceEvents = []; // Confirmed AI action trace points for current target/geometry only (never plaintext typed text)

  // DOM References
  const el = {
    targetTrigger: rootEl.querySelector('#targetTrigger'),
    statusDot: rootEl.querySelector('#statusDot'),
    protoTag: rootEl.querySelector('#protoTag'),
    targetName: rootEl.querySelector('#targetName'),
    resMeta: rootEl.querySelector('#resMeta'),
    connToggleBtn: rootEl.querySelector('#connToggleBtn'),
    controlBadge: rootEl.querySelector('#controlBadge'),
    takeoverBtn: rootEl.querySelector('#takeoverBtn'),
    estopBtn: rootEl.querySelector('#estopBtn'),
    traceBtn: rootEl.querySelector('#traceBtn'),
    gridBtn: rootEl.querySelector('#gridBtn'),
    liveBtn: rootEl.querySelector('#liveBtn'),
    refreshBtn: rootEl.querySelector('#refreshBtn'),
    contextBar: rootEl.querySelector('#contextBar'),
    stage: rootEl.querySelector('#stage'),
    deviceFrame: rootEl.querySelector('#deviceFrame'),
    screenSurface: rootEl.querySelector('#screenSurface'),
    screenCanvas: rootEl.querySelector('#screenCanvas'),
    gridSvg: rootEl.querySelector('#gridSvg'),
    traceSvg: rootEl.querySelector('#traceSvg'),
    lostBanner: rootEl.querySelector('#lostBanner'),
    lostBannerTitle: rootEl.querySelector('#lostBannerTitle'),
    lostBannerSub: rootEl.querySelector('#lostBannerSub'),
    lostReconnectBtn: rootEl.querySelector('#lostReconnectBtn'),
    pickerPopover: rootEl.querySelector('#pickerPopover'),
    pickerSearch: rootEl.querySelector('#pickerSearch'),
    pickerList: rootEl.querySelector('#pickerList'),
    addAndroidBtn: rootEl.querySelector('#addAndroidBtn'),
    addVncBtn: rootEl.querySelector('#addVncBtn'),
    modalBackdrop: rootEl.querySelector('#modalBackdrop'),
    modalTitle: rootEl.querySelector('#modalTitle'),
    modalBody: rootEl.querySelector('#modalBody'),
    modalFoot: rootEl.querySelector('#modalFoot'),
    modalCloseBtn: rootEl.querySelector('#modalCloseBtn'),
    telemetryLine: rootEl.querySelector('#telemetryLine'),
    coordReadout: rootEl.querySelector('#coordReadout'),
  };

  buildGridSvg(el.gridSvg);

  // Production transport only: injected test transport OR real Kiki panel postMessage bridge.
  // Never auto-fall back to a simulated mock catalog.
  const transport = options.transport || createKikiPanelTransport({
    onPresentation(pres) {
      if (pres?.theme === 'dark' || pres?.theme === 'light') {
        document.documentElement.setAttribute('data-theme', pres.theme);
      }
      if (pres?.tokens && typeof pres.tokens === 'object') {
        for (const [k, v] of Object.entries(pres.tokens)) {
          if (k.startsWith('--color-') && typeof v === 'string') {
            document.documentElement.style.setProperty(k, v);
          }
        }
      }
      if (typeof pres?.locale === 'string' && pres.locale.trim()) {
        locale = pres.locale.trim();
        renderAll();
      }
    },
    onVisibility(vis) {
      panelVisible = vis;
      syncPlayback();
    },
  });

  let activeInputRef = '';
  let catalogSnapshot = null;
  let disposed = false;
  let reconnectTimer;
  let reconnectDelay = 100;
  let revoked = false;
  const gestureEpochUpgrades = new Map();

  function applyInputResultFeedback(res, outgoingEnvelope, targetId) {
    if (outgoingEnvelope.bindingRef !== session.getState().bindingRef) return;
    const gId = outgoingEnvelope?.gestureId;
    if (res?.cleanupConfirmed === false) {
      const reasons = res.cleanupUnconfirmed ?? res.cleanup_unconfirmed;
      const detail = Array.isArray(reasons) ? reasons.join(' · ') : reasons;
      actionNotice = {
        kind: 'input',
        targetKey: targetId,
        cleanupPending: true,
        message: [res.ok === false && (res.message || res.error?.message || res.code || res.error?.code), detail || res.gestureEndError || 'cleanup_unconfirmed'].filter(Boolean).join(' · '),
      };
      renderHeaderAndContext();
      renderLostBanner();
    }
    if (!res || res.ok === false) {
      const detail = res?.message || res?.error?.message || res?.code || res?.error?.code || 'input_rejected';
      el.coordReadout.textContent = isZh() ? `输入失败 · ${detail}` : `Input failed · ${detail}`;
      return;
    }
    const confirmedTarget = res.targetId || targetId;
    if (res.control) {
      picker.updateTargetControl(confirmedTarget, res.control);
      if (confirmedTarget === session.getState().targetKey) {
        inputRouter.setControlState({
          holder: res.control.holder || 'free',
          kind: res.control.kind || 'soft',
        });
        if (res.control.epoch !== undefined) {
          const confirmedEpoch = res.control.epoch;
          if (gId && outgoingEnvelope.gesturePhase === 'begin') {
            gestureEpochUpgrades.set(gId, {
              preBeginEpoch: outgoingEnvelope.leaseEpoch,
              confirmedEpoch,
            });
          }
          inputRouter.setBinding({ leaseEpoch: confirmedEpoch });
        }
      }
      renderHeaderAndContext();
    }
    if (gId && outgoingEnvelope.gesturePhase === 'end') {
      gestureEpochUpgrades.delete(gId);
    }
  }

  const inputStreamQueue = createCoalescingInputQueue({
    send(stampedEnvelope, streamSeq) {
      if (!inputStreamHandle || inputStreamHandle.isClosed?.()) {
        return { ok: false, error: 'input_stream_closed' };
      }
      let outgoingEnvelope = stampedEnvelope;
      const gId = stampedEnvelope.gestureId;
      if (gId && gestureEpochUpgrades.has(gId)) {
        const upg = gestureEpochUpgrades.get(gId);
        if (stampedEnvelope.leaseEpoch === upg.preBeginEpoch) {
          outgoingEnvelope = { ...stampedEnvelope, leaseEpoch: upg.confirmedEpoch };
        }
      }
      return inputStreamHandle.sendAction({
        type: 'humanAction',
        bindingRef: outgoingEnvelope.bindingRef,
        gestureId: gId || null,
        seq: streamSeq,
        phase: outgoingEnvelope.gesturePhase || 'active',
        kind: outgoingEnvelope.kind,
        payload: {
          targetId: outgoingEnvelope.targetId,
          inputEnvelope: outgoingEnvelope,
        },
      });
    },
  });

  function closeInput() {
    activeInputRef = '';
    inputRouter.setReadOnlyPreview(true);
    inputStreamQueue.reset();
    gestureEpochUpgrades.clear();
    inputStreamHandle?.close();
    inputStreamHandle = null;
  }

  async function pairInput(state) {
    const ref = state.bindingRef;
    if (ref === activeInputRef) return;
    closeInput();
    aiTraceEvents = [];
    renderAiTraceOverlay();
    if (!ref || !transport.openInputStream || disposed || revoked) return;
    activeInputRef = ref;
    try {
      const port = await transport.openInputStream({ bindingRef: ref, targetId: state.targetKey }, {
        onAck(ack) {
          if (activeInputRef !== ref) return;
          const orig = inputStreamQueue.handleAck(ack);
          if (orig) {
            applyInputResultFeedback(ack, orig, orig.targetId || session.getState().targetKey);
          }
        },
        onEvent(msg) {
          if (activeInputRef === ref && (msg.type === 'runtimeRestarted' || msg.type === 'scopeRevoked')) {
            closeInput();
            session.freezeSelection();
          }
        },
        onClose(reason, code) {
          if (code === 4003) revoked = true;
          if (activeInputRef !== ref) return;
          closeInput();
          if (!disposed && !revoked && liveEnabled) void session.open(state.targetKey);
        },
      });
      if (ref !== activeInputRef || disposed) return port.close();
      inputStreamHandle = port;
      inputRouter.setReadOnlyPreview(false);
    } catch (err) {
      if (ref !== activeInputRef) return;
      closeInput();
      actionNotice = { kind: 'input', message: err.message, retryAction: () => session.open(state.targetKey) };
      renderLostBanner();
    }
  }

  const inputRouter = createInputRouter({
    onEmitInput(envelope) {
      if (inputStreamHandle && envelope.bindingRef === activeInputRef) inputStreamQueue.enqueue(envelope);
    },
  });

  inputRouter.setReadOnlyPreview(true);
  const frameSink = createFrameSink({
    canvas: el.screenCanvas,
    onRequestKeyframe({ reason }) {
      session.requestKeyframe(reason);
    },
    onCodecFailed({ codec }) {
      session.handleCodecFailed(codec);
    },
    onFramePresented(info) {
      session.notifyFramePresented(info);
      session.reportPresentation(info, Math.max(el.screenCanvas.clientWidth, el.screenCanvas.clientHeight));
      layoutStage();
      renderAiTraceOverlay();
      renderTelemetry();
    },
    onStats() {
      renderTelemetry();
    },
  });

  const session = createScreenSession({
    transport,
    frameSink,
    inputRouter,
    onStateChange(state) {
      void pairInput(state);
      layoutStage();
      renderHeaderAndContext();
      renderLostBanner();
      renderTelemetry();
    },
    onTakeoverEvent(msg) {
      if (typeof msg.emergencyLatched === 'boolean') {
        emergencyLatched = msg.emergencyLatched;
      }
      const eventTarget = msg.targetKey || msg.targetId || null;
      if (eventTarget) {
        const nextCtrl = msg.control || (typeof msg.takeoverActive === 'boolean'
          ? {
              holder: msg.takeoverActive ? 'human' : 'free',
              kind: msg.takeoverKind || (msg.takeoverActive ? 'manual_lock' : 'soft'),
            }
          : null);
        if (nextCtrl) {
          picker.updateTargetControl(eventTarget, nextCtrl);
        }
      }
      renderHeaderAndContext();
    },
    onExternalSelect(nextKey) {
      if (!picker.getViewModel().pendingSelectKey && nextKey && nextKey !== session.getState().targetKey) {
        void session.switchTarget(nextKey);
      }
    },
  });

  const picker = createTargetPicker({
    async onSelect(nextKey, ctx = null) {
      session.freezeSelection();
      const isCurrent = () => (typeof ctx?.isCurrent === 'function' ? ctx.isCurrent() : true);
      let res = null;
      try {
        res = await transport.call('select', { targetId: nextKey });
      } catch (err) {
        res = { ok: false, code: err?.code || 'select_error', message: err?.message || String(err) };
      }
      if (!isCurrent()) {
        return { ok: false, stale: true, targetId: nextKey };
      }
      if (!res || res.ok === false) {
        const reason = res?.message || res?.detail || res?.code || res?.error || (isZh() ? '目标切换失败' : 'target_select_failed');
        actionNotice = {
          kind: 'select',
          targetKey: nextKey,
          code: res?.code || res?.error || 'select_failed',
          message: reason,
          retryAction: () => {
            void picker.selectTarget(nextKey);
          },
        };
        el.coordReadout.textContent = isZh() ? `切换失败 · ${nextKey} · ${reason}` : `Select failed · ${nextKey} · ${reason}`;
        renderHeaderAndContext();
        renderLostBanner();
        if (liveEnabled && session.getState().targetKey) void session.open(session.getState().targetKey);
        return res || { ok: false, targetId: nextKey, code: 'select_failed', message: reason };
      }
      actionNotice = null;
      pickerOpen = false;
      if (res.snapshot && Array.isArray(res.snapshot.records)) {
        emergencyLatched = Boolean(res.snapshot.emergency_latched);
        catalogSnapshot = res.snapshot;
        inputRouter.setControlState({ emergencyLatched });
        picker.applySnapshot(res.snapshot);
      }
      const confirmedKey = res.selectedTargetId || res.targetId || nextKey;
      renderPicker();
      renderHeaderAndContext();
      renderLostBanner();
      // Switch stream only after backend confirmed the target change.
      await session.switchTarget(confirmedKey);
      if (!isCurrent()) {
        return { ok: false, stale: true, targetId: confirmedKey };
      }
      return res;
    },
    async onLifecycle(req) {
      const res = await transport.call('lifecycle', req);
      if (res?.snapshot) {
        picker.applySnapshot(res.snapshot);
      }
      return res;
    },
    async onBindCandidate({ targetKey, sessionId }) {
      const res = await transport.call('lifecycle', { target: targetKey, op: 'bind', sessionId });
      if (res?.ok === false) return res;
      if (res?.snapshot) {
        picker.applySnapshot(res.snapshot);
      }
      await picker.selectTarget(targetKey);
      return res;
    },
    async onTransientAuthSubmit(payload) {
      // Distinguish Android `pair` vs `connect` and PVE VM vs direct/tunneled VNC.
      // Bind transient credential in-memory to (target, op, sessionId) and zero after dispatch.
      const sessionId = session.getState().subscriptionId || `panel-auth-${Date.now()}`;
      let op = 'connect';
      let target = '';
      let address;
      let sshHost;
      const transientCredential = { sessionId };

      if (payload.kind === 'android_wireless' || payload.kind === 'android_pair') {
        const mode = payload.mode === 'connect' ? 'connect' : 'pair';
        op = mode;
        address = String(payload.address || '').trim();
        target = payload.targetKey || (address ? `phone:${address}` : '');
        if (mode === 'pair' && payload.pairingCode) {
          transientCredential.pairingCode = String(payload.pairingCode);
        }
      } else {
        const mode = payload.mode === 'pve' ? 'pve' : 'vnc';
        op = 'connect';
        if (mode === 'pve') {
          const pveHost = String(payload.sshHost || payload.host || '').trim();
          const vmid = String(payload.vmid || '').trim();
          sshHost = pveHost || undefined;
          target = (pveHost && vmid) ? `pve:${pveHost}:${vmid}` : (payload.targetKey || '');
          if (payload.password) {
            transientCredential.ticket = String(payload.password);
          }
        } else {
          const host = String(payload.host || '').trim();
          const port = String(payload.port || '5900').trim();
          sshHost = String(payload.sshHost || '').trim() || undefined;
          target = host ? (host.startsWith('vnc:') ? host : `vnc:${host}:${port}`) : (payload.targetKey || '');
          address = host ? `${host}:${port}` : undefined;
          if (payload.password) {
            transientCredential.password = String(payload.password);
          }
        }
      }

      transientCredential.target = target;
      transientCredential.op = op;
      try {
        const res = await transport.call('lifecycle', {
          target,
          op,
          sessionId,
          ...(address ? { address } : {}),
          ...(sshHost ? { sshHost } : {}),
          ...(payload.credentialRef ? { credentialRef: payload.credentialRef } : {}),
          transientCredential,
        });
        if (res?.ok !== false && res?.snapshot) {
          picker.applySnapshot(res.snapshot);
        }
        return res;
      } finally {
        for (const k of ['password', 'pairingCode', 'ticket']) {
          if (k in transientCredential) {
            transientCredential[k] = '';
            delete transientCredential[k];
          }
        }
      }
    },
    onChange() {
      renderAll();
    },
  });

  async function executeTakeoverToggle(nextActive, { retryCleanup = false, targetKey = null } = {}) {
    const selKey = targetKey || picker.getViewModel().selectedKey;
    if (!selKey) return { ok: false, reason: 'no_target_selected' };
    let res = null;
    try {
      res = await transport.call('takeover', {
        targetId: selKey,
        active: nextActive,
        kind: nextActive ? 'manual_lock' : 'soft',
        reason: nextActive ? 'Locked from Dive Preview' : 'Released from Dive Preview',
        ...(retryCleanup ? { retryCleanup: true } : {}),
      });
    } catch (err) {
      res = { ok: false, code: err?.code || 'takeover_error', message: err?.message || String(err) };
    }
    if (!res || res.ok === false) {
      const errCode = res?.code || res?.error || '';
      const cleanupPending = Boolean(
        res?.cleanupPending
        || res?.cleanup_pending
        || res?.cleanupConfirmed === false
        || errCode === 'cleanup_pending'
        || errCode === 'takeover_cleanup_unconfirmed'
        || errCode === 'takeover_stop_failed'
        || errCode === 'takeover_cleanup_failed',
      );
      const lockedActive = Boolean(
        res?.localLocked === true
        || res?.takeoverActive === true
        || res?.controlledBy === 'human',
      );
      const reason = res?.message || res?.detail || res?.code || res?.error || (isZh() ? '人工接管操作失败' : 'takeover_failed');
      if (lockedActive) {
        const lockedControl = {
          holder: 'human',
          kind: 'manual_lock',
          cause: errCode || reason,
        };
        picker.updateTargetControl(selKey, lockedControl);
        if (selKey === session.getState().targetKey) {
          inputRouter.setControlState({ holder: 'human', kind: 'manual_lock' });
        }
      }
      actionNotice = {
        kind: 'takeover',
        targetKey: selKey,
        code: errCode || (cleanupPending ? 'takeover_cleanup_unconfirmed' : 'takeover_failed'),
        message: reason,
        cleanupPending,
        lockedActive,
        retryAction: () => {
          void executeTakeoverToggle(nextActive, { retryCleanup: cleanupPending, targetKey: selKey });
        },
      };
      el.coordReadout.textContent = isZh()
        ? `接管失败 · ${selKey} · ${reason}`
        : `Takeover failed · ${selKey} · ${reason}`;
      renderHeaderAndContext();
      renderLostBanner();
      return res || { ok: false, code: 'takeover_failed', message: reason };
    }
    actionNotice = null;
    if (res.snapshot) {
      emergencyLatched = Boolean(res.snapshot.emergency_latched);
      picker.applySnapshot(res.snapshot);
    } else {
      const confirmedTarget = res.targetId || selKey;
      const confirmedControl = res.control || {
        holder: res.takeoverActive ? 'human' : 'free',
        kind: res.takeoverActive ? 'manual_lock' : 'soft',
      };
      picker.updateTargetControl(confirmedTarget, confirmedControl);
      if (confirmedTarget === session.getState().targetKey) {
        inputRouter.setControlState({
          holder: confirmedControl.holder,
          kind: confirmedControl.kind,
        });
      }
    }
    renderHeaderAndContext();
    renderLostBanner();
    return res;
  }

  const controlBadge = createControlBadgeController({
    onTakeoverToggle: executeTakeoverToggle,
    async onEmergencyToggle(nextLatched) {
      // Strictly backend-confirmed: NEVER optimistically mark UI E-Stop Latched before receipt!
      // Route high-priority E-Stop through the open `catalog` stream when available (§5.4).
      let res = null;
      try {
        if (catalogStreamHandle && typeof catalogStreamHandle.sendEmergencyStop === 'function') {
          res = await catalogStreamHandle.sendEmergencyStop({ latched: Boolean(nextLatched), reason: 'panel_estop' });
        } else {
          res = { ok: false, unconfirmed: true, code: 'catalog_stream_closed' };
        }
      } catch (err) {
        res = { ok: false, confirmed: false, unconfirmed: true, message: err?.message || String(err) };
      }
      if (res?.emergencyStopSupported === false || res?.code === 'unsupported_capability') {
        runtimeCapabilities.emergencyStop = false;
      }
      if (res && res.ok === true && res.confirmed !== false) {
        emergencyUnconfirmed = false;
        emergencyLatched = Boolean(res.emergencyLatched ?? res.snapshot?.emergency_latched ?? nextLatched);
        if (actionNotice?.kind === 'estop') actionNotice = null;
        if (res.snapshot) picker.applySnapshot(res.snapshot);
        inputRouter.setControlState({ emergencyLatched });
      } else if (nextLatched && (res?.unconfirmed === true || res?.confirmed === false || res?.ok === false)) {
        emergencyUnconfirmed = true;
        actionNotice = {
          kind: 'estop',
          code: res?.code || 'emergency_stop_unconfirmed',
          message: res?.message || (isZh() ? '链路中断，急停未确认' : 'Link interrupted — Emergency Stop unconfirmed'),
          retryAction: () => {
            void controlBadge.triggerEmergencyStop();
          },
        };
      }
      renderHeaderAndContext();
      renderLostBanner();
      return res;
    },
    async onContextAction(act) {
      const vm = picker.getViewModel();
      const selKey = session.getState().targetKey || vm.selectedKey;
      if (!selKey) return { ok: false, reason: 'no_target_selected' };
      const rec = (vm.selectedRecord && vm.selectedRecord.key === selKey)
        ? vm.selectedRecord
        : ((Array.isArray(vm.groups) ? vm.groups.flatMap((g) => g.items || []).find((r) => r.key === selKey) : null) || vm.selectedRecord);
      if (act.kind === 'open_vnc_auth') {
        const defaultMode = selKey.startsWith('pve:') ? 'pve' : 'vnc';
        picker.openTransientForm('remote_desktop', selKey, { mode: defaultMode });
        return { ok: true };
      }
      if (act.kind === 'lifecycle_reconnect') {
        const res = await picker.triggerRowAction(selKey, 'reconnect');
        if (res?.ok !== false && liveEnabled) {
          void session.open(selKey);
        }
        return res;
      }
      if (act.kind === 'windows_rescue' || act.kind === 'windows_focus') {
        const hwnd = rec?.connection?.live_ref || rec?.hwnd || rec?.windowId || undefined;
        return transport.call('windows', {
          action: act.kind === 'windows_rescue' ? 'rescue' : 'focus',
          targetId: selKey,
          ...(hwnd ? { hwnd } : {}),
        });
      }
      return inputRouter.pulse(act);
    },
    async onSendText(text) {
      return inputRouter.pulse({ kind: 'type', text });
    },
  });

  function currentGeometry() {
    const ss = session.getState();
    const rec = picker.getViewModel().selectedRecord;
    const geom = ss.geometry || rec?.geometry;
    const stats = frameSink.getStats();
    const srcW = geom?.source_px?.[0] || geom?.sourceWidth || stats.sourceWidth || 0;
    const srcH = geom?.source_px?.[1] || geom?.sourceHeight || stats.sourceHeight || 0;
    return {
      sourceWidth: srcW || 1280,
      sourceHeight: srcH || 720,
      hasRealDimensions: Boolean(srcW > 0 && srcH > 0),
      contentRect: geom?.content_rect || geom?.contentRect || { x: 0, y: 0, width: srcW || 1280, height: srcH || 720 },
      rotation: geom?.rotation || 0,
    };
  }

  function layoutStage() {
    const rect = el.stage.getBoundingClientRect();
    const geom = currentGeometry();
    const pad = rect.width <= 560 ? 10 : 18;
    const rec = picker.getViewModel().selectedRecord;
    const isPhone = rec ? classifyTargetGroup(rec) === 'phone' : false;
    const borderPx = isPhone ? 4 : 1;
    activeLayout = computeProportionalStageLayout({
      stageWidth: Math.max(120, rect.width - borderPx * 2),
      stageHeight: Math.max(120, rect.height - borderPx * 2),
      sourceWidth: geom.sourceWidth,
      sourceHeight: geom.sourceHeight,
      rotation: geom.rotation,
      padding: pad,
    });
    // With `box-sizing: content-box` on .device-frame, width/height sets the exact inner canvas box!
    el.deviceFrame.style.width = `${Math.max(80, Math.round(activeLayout.width))}px`;
    el.deviceFrame.style.height = `${Math.max(80, Math.round(activeLayout.height))}px`;
    el.deviceFrame.dataset.kind = isPhone ? 'phone' : 'desktop';
  }

  function renderHeaderAndContext() {
    const vm = picker.getViewModel();
    const ss = session.getState();
    const rec = vm.selectedRecord;
    const geom = currentGeometry();

    el.protoTag.textContent = rec ? describeTargetProtocolBadge(rec) : '--';
    el.targetName.textContent = rec?.label || vm.selectedKey || (isZh() ? '未连接宿主' : 'Disconnected');
    if (el.targetTrigger) {
      el.targetTrigger.dataset.pending = String(Boolean(vm.pendingSelectKey));
      if (vm.pendingSelectKey) {
        el.targetTrigger.dataset.pendingTarget = vm.pendingSelectKey;
      } else {
        delete el.targetTrigger.dataset.pendingTarget;
      }
    }
    el.resMeta.textContent = vm.pendingSelectKey && vm.pendingSelectKey !== vm.selectedKey
      ? (isZh() ? `切换中 → ${vm.pendingSelectKey}…` : `Switching → ${vm.pendingSelectKey}…`)
      : (geom.hasRealDimensions
        ? `${geom.sourceWidth}×${geom.sourceHeight}`
        : (rec?.connection?.phase === 'detached' ? (isZh() ? '未连接' : 'Detached') : '--'));

    const isLost = ss.phase === 'lost' || rec?.connection?.phase === 'lost' || Boolean(standaloneNotice);
    const isDetached = rec?.connection?.phase === 'detached';
    const isLocal = rec ? classifyTargetGroup(rec) === 'local' : true;

    const ctrl = rec?.control || { holder: 'free', kind: 'soft', epoch: 0 };
    const { badge, contextual } = controlBadge.update({
      targetRecord: rec,
      control: ctrl,
      emergencyLatched,
      emergencyUnconfirmed,
      cleanupPending: Boolean(actionNotice?.cleanupPending),
      emergencyStopSupported: runtimeCapabilities.emergencyStop,
      lifecycleSupported: runtimeCapabilities.lifecycle,
      windowRescueSupported: runtimeCapabilities.windowRescue,
      sessionPhase: isLost ? 'lost' : ss.phase,
      locale,
    });

    el.statusDot.dataset.tone = isLost || emergencyLatched || emergencyUnconfirmed || actionNotice?.cleanupPending
      ? 'danger'
      : (ctrl.holder === 'human' ? 'warn' : (ss.phase === 'streaming' ? 'ok' : 'accent'));

    el.controlBadge.dataset.tone = badge.tone;
    el.controlBadge.textContent = badge.badgeLabel;

    el.takeoverBtn.hidden = !badge.showTakeoverButton || Boolean(standaloneNotice);
    el.takeoverBtn.textContent = badge.takeoverButtonLabel;
    el.takeoverBtn.className = `btn ${badge.tone === 'warn' ? 'warn-solid' : (badge.tone === 'danger' ? 'danger' : '')}`;

    el.estopBtn.hidden = !badge.showEstopButton;
    el.estopBtn.disabled = !badge.showEstopButton;
    el.estopBtn.textContent = badge.estopButtonLabel;
    el.estopBtn.className = `btn danger${badge.estopActive ? ' active' : ''}`;

    if (isLocal || isLost || !runtimeCapabilities.lifecycle) {
      el.connToggleBtn.hidden = true;
    } else {
      el.connToggleBtn.hidden = false;
      el.connToggleBtn.textContent = isDetached
        ? (isZh() ? '连接' : 'Connect')
        : (isZh() ? '断开' : 'Disconnect');
    }

    const supportsSoft = Boolean(ctrl?.policy?.last_actor_wins);
    if (rec && ss.targetKey && rec.key === ss.targetKey && ctrl?.policy) {
      inputRouter.setBinding({ supportsSoftTakeover: supportsSoft });
    }
    const isInteractive = !isLost && !emergencyLatched && ss.phase !== 'paused';
    el.screenSurface.dataset.interactive = String(isInteractive);
    el.screenSurface.dataset.lost = String(isLost);
    el.deviceFrame.dataset.takeover = String(ctrl.holder === 'human' && !isLost);
    el.deviceFrame.dataset.lost = String(isLost);

    // Contextual capability strip — preserve live phone text input DOM across 2s frameMeta heartbeats
    // so focused CJK/IME drafts are NEVER destroyed during periodic metadata updates.
    el.contextBar.hidden = !contextual.visible;
    if (!contextual.visible) {
      if (contextBarState.signature !== 'hidden') {
        el.contextBar.replaceChildren();
        contextBarState = { signature: 'hidden', buttons: [], textInput: null, sendBtn: null };
      }
      return;
    }

    const actionSig = contextual.actions.map((a) => `${a.id}:${a.label}:${Boolean(a.emphasized)}`).join('|');
    const nextSig = `${contextual.mode}|${vm.selectedKey || ''}|${actionSig}|${Boolean(contextual.hasTextInput)}|${isZh() ? 'zh' : 'en'}`;
    if (contextBarState.signature === nextSig) {
      for (let i = 0; i < contextual.actions.length; i += 1) {
        const btn = contextBarState.buttons[i];
        if (btn) btn.disabled = Boolean(contextual.actions[i].disabled);
      }
      if (contextBarState.textInput) {
        contextBarState.textInput.placeholder = contextual.textPlaceholder;
        contextBarState.textInput.disabled = Boolean(contextual.writesDisabled);
      }
      if (contextBarState.sendBtn) {
        contextBarState.sendBtn.disabled = Boolean(contextual.writesDisabled);
      }
    } else {
      el.contextBar.replaceChildren();
      const buttons = [];
      for (const act of contextual.actions) {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = `btn${act.emphasized ? ' primary' : ''}`;
        btn.textContent = act.label;
        btn.disabled = Boolean(act.disabled);
        btn.addEventListener('click', () => {
          if (btn.disabled) return;
          void controlBadge.triggerContextAction(act.action);
        });
        el.contextBar.appendChild(btn);
        buttons.push(btn);
      }
      let textInput = null;
      let sendBtn = null;
      if (contextual.hasTextInput) {
        const form = document.createElement('form');
        form.className = 'phone-text-form';
        textInput = document.createElement('input');
        textInput.type = 'text';
        textInput.className = 'phone-text-input';
        textInput.placeholder = contextual.textPlaceholder;
        textInput.disabled = Boolean(contextual.writesDisabled);
        sendBtn = document.createElement('button');
        sendBtn.type = 'submit';
        sendBtn.className = 'btn primary';
        sendBtn.textContent = isZh() ? '发送' : 'Send';
        sendBtn.disabled = Boolean(contextual.writesDisabled);
        form.append(textInput, sendBtn);
        form.addEventListener('submit', (ev) => {
          ev.preventDefault();
          if (textInput.disabled) return;
          const val = textInput.value;
          if (!val) return;
          textInput.value = '';
          void controlBadge.submitTextInput(val);
        });
        el.contextBar.appendChild(form);
      }
      contextBarState = { signature: nextSig, buttons, textInput, sendBtn };
    }
  }

  function renderLostBanner() {
    const ss = session.getState();
    const rec = picker.getViewModel().selectedRecord;
    const isLost = ss.phase === 'lost' || rec?.connection?.phase === 'lost' || Boolean(standaloneNotice);
    const hasNotice = Boolean(actionNotice);
    el.lostBanner.hidden = !isLost && !hasNotice;
    if (!isLost && !hasNotice) {
      delete el.lostBanner.dataset.noticeKind;
      return;
    }
    if (standaloneNotice) {
      el.lostBanner.dataset.noticeKind = 'standalone';
      el.lostBannerTitle.textContent = isZh()
        ? '未检测到 Kiki 宿主桥接 · 只读空态'
        : 'No Kiki Host Bridge · Preview Disconnected';
      el.lostBannerSub.textContent = standaloneNotice;
      el.lostReconnectBtn.hidden = true;
      return;
    }
    if (hasNotice && !isLost) {
      el.lostBanner.dataset.noticeKind = actionNotice.kind;
      const targetPrefix = actionNotice.targetKey ? `${actionNotice.targetKey} · ` : '';
      if (actionNotice.kind === 'select') {
        el.lostBannerTitle.textContent = isZh()
          ? '切换目标失败 · 已保留原生效目标'
          : 'Target Switch Failed · Previous Target Retained';
      } else if (actionNotice.kind === 'estop') {
        el.lostBannerTitle.textContent = isZh()
          ? '急停未确认 · 链路中断或等待响应'
          : 'E-Stop Unconfirmed · Link Interrupted';
      } else if (actionNotice.kind === 'input') {
        el.lostBannerTitle.textContent = isZh() ? '键鼠释放未确认' : 'Input release unconfirmed';
      } else if (actionNotice.kind === 'takeover') {
        el.lostBannerTitle.textContent = actionNotice.cleanupPending
          ? (isZh() ? '手动接管清理待确认 · 人类锁仍生效' : 'Takeover Cleanup Pending · Human Lock Active')
          : (actionNotice.lockedActive
            ? (isZh() ? '手动接管仍处于锁定状态' : 'Human Takeover Remains Active')
            : (isZh() ? '手动接管失败 · 控制权未变更' : 'Manual Takeover Failed · Control Unchanged'));
      } else {
        el.lostBannerTitle.textContent = isZh()
          ? '预览状态刷新失败'
          : 'Preview State Refresh Failed';
      }
      el.lostBannerSub.textContent = `${targetPrefix}${actionNotice.message}`;
      el.lostReconnectBtn.hidden = typeof actionNotice.retryAction !== 'function';
      el.lostReconnectBtn.textContent = actionNotice.cleanupPending
        ? (isZh() ? '重试清理' : 'Retry Cleanup')
        : (isZh() ? '重试' : 'Retry');
      return;
    }
    el.lostBanner.dataset.noticeKind = 'lost';
    el.lostReconnectBtn.hidden = false;
    const ts = ss.lostSinceMs ? new Date(ss.lostSinceMs).toLocaleTimeString() : '--:--:--';
    const reason = ss.lostReason || rec?.connection?.reason || 'target_disconnected';
    el.lostBannerTitle.textContent = isZh()
      ? '目标连接已断开 · 末帧已冻结 · 输入物理锁定'
      : 'Target Disconnected · Last Frame Frozen · Input Locked';
    el.lostBannerSub.textContent = `${rec?.key || ss.targetKey} · ${ts} · ${reason}`;
    el.lostReconnectBtn.textContent = isZh() ? '重新连接' : 'Reconnect';
  }

  function renderTelemetry() {
    const ss = session.getState();
    const st = frameSink.getStats();
    const geom = currentGeometry();
    const codec = ss.actualCodec && ss.actualCodec !== 'none' ? ss.actualCodec : st.actualCodec;
    const degraded = st.degradedReason || ss.degradedReason;
    const parts = [
      codec || 'idle',
      geom.hasRealDimensions ? `${geom.sourceWidth}×${geom.sourceHeight}` : '--',
      `${st.presentedFps}/${st.arrivedFps} fps`,
      `ep ${ss.epoch}`,
      ...(degraded ? [`degraded:${degraded}`] : []),
    ];
    el.telemetryLine.textContent = parts.join('  ·  ');
  }

  function renderPicker() {
    el.pickerPopover.hidden = !pickerOpen;
    if (!pickerOpen) return;
    const vm = picker.getViewModel();
    el.pickerSearch.placeholder = isZh() ? '搜索本机、UU、PVE/VNC、V42 或 Android 设备...' : 'Filter local, UU, PVE/VNC, V42, or Android targets...';
    el.addAndroidBtn.textContent = isZh() ? '+ Android 无线' : '+ Android Wireless';
    el.addVncBtn.textContent = isZh() ? '+ PVE / VNC' : '+ PVE / VNC';

    el.pickerList.replaceChildren();
    for (const grp of vm.groups) {
      if (grp.items.length === 0) continue;
      const heading = document.createElement('div');
      heading.className = 'picker-group-title';
      heading.textContent = isZh() ? grp.labelZh : grp.labelEn;
      el.pickerList.appendChild(heading);

      for (const item of grp.items) {
        const row = document.createElement('div');
        row.className = 'picker-row';
        row.dataset.selected = String(item.isSelected);
        row.dataset.pending = String(Boolean(item.isPending));
        row.dataset.lost = String(item.isFrozenLost);

        const mainBtn = document.createElement('button');
        mainBtn.type = 'button';
        mainBtn.className = 'picker-row-main';
        const dot = document.createElement('span');
        dot.className = 'status-dot';
        dot.dataset.tone = item.connection?.phase === 'lost'
          ? 'danger'
          : (item.control?.holder === 'human' ? 'warn' : (item.connection?.phase === 'ready' ? 'ok' : 'neutral'));
        const badge = document.createElement('span');
        badge.className = 'proto-tag';
        badge.textContent = item.protocolBadge;

        const meta = document.createElement('div');
        meta.className = 'picker-row-meta';
        const label = document.createElement('span');
        label.className = 'picker-row-label';
        label.textContent = item.label || item.key;
        const sub = document.createElement('span');
        sub.className = 'picker-row-sub';
        const dims = item.isPending
          ? (isZh() ? '切换中…' : 'Switching…')
          : (item.geometry?.source_px ? `${item.geometry.source_px[0]}×${item.geometry.source_px[1]}` : (item.connection?.phase || item.presence));
        sub.textContent = `${item.key} · ${dims}`;
        meta.append(label, sub);

        mainBtn.append(dot, badge, meta);
        mainBtn.addEventListener('click', () => {
          void picker.selectTarget(item.key);
        });

        const actionsWrap = document.createElement('div');
        actionsWrap.className = 'picker-row-actions';
        for (const op of item.availableActions) {
          const abtn = document.createElement('button');
          abtn.type = 'button';
          abtn.className = `btn${op === 'connect' || op === 'reconnect' || op === 'bind' ? ' primary' : (op === 'forget' ? ' danger' : '')}`;
          const labels = {
            connect: isZh() ? '连接' : 'Connect',
            reconnect: isZh() ? '重连' : 'Reconnect',
            disconnect: isZh() ? '断开' : 'Disconnect',
            forget: isZh() ? '移除' : 'Forget',
            bind: isZh() ? '绑定窗口' : 'Bind',
            cancel: isZh() ? '取消' : 'Cancel',
          };
          abtn.textContent = labels[op] || op;
          abtn.addEventListener('click', (ev) => {
            ev.stopPropagation();
            void picker.triggerRowAction(item.key, op);
          });
          actionsWrap.appendChild(abtn);
        }

        row.append(mainBtn, actionsWrap);
        el.pickerList.appendChild(row);
      }
    }

    // Separated Software View section for host-supplied `browser_sources` (P2-C slot; §5.1)
    if (Array.isArray(vm.browserSources) && vm.browserSources.length > 0) {
      const divider = document.createElement('div');
      divider.className = 'picker-group-title picker-software-title';
      divider.textContent = isZh() ? '浏览器页（软件视图）' : 'Browser Pages (Software View)';
      el.pickerList.appendChild(divider);
      for (const bsrc of vm.browserSources) {
        const row = document.createElement('div');
        row.className = 'picker-row picker-browser-row';
        const mainBtn = document.createElement('button');
        mainBtn.type = 'button';
        mainBtn.className = 'picker-row-main';
        const badge = document.createElement('span');
        badge.className = 'proto-tag';
        badge.textContent = 'WEB';
        const meta = document.createElement('div');
        meta.className = 'picker-row-meta';
        const label = document.createElement('span');
        label.className = 'picker-row-label';
        label.textContent = bsrc.title || bsrc.url || bsrc.id || 'Browser Page';
        const sub = document.createElement('span');
        sub.className = 'picker-row-sub';
        sub.textContent = [bsrc.host, bsrc.profile, bsrc.url].filter(Boolean).join(' · ') || 'browser-page';
        meta.append(label, sub);
        mainBtn.append(badge, meta);
        mainBtn.addEventListener('click', () => {
          el.coordReadout.textContent = isZh()
            ? `浏览器软件视图 · ${label.textContent}（宿主浏览器桥接就绪后启用）`
            : `Browser software view · ${label.textContent} (available once host browser stream is mounted)`;
        });
        row.append(mainBtn);
        el.pickerList.appendChild(row);
      }
    }
  }

  function renderAiTraceOverlay() {
    if (!el.traceSvg) return;
    el.traceSvg.toggleAttribute('hidden', !traceVisible);
    el.traceSvg.replaceChildren();
    if (!traceVisible || aiTraceEvents.length === 0) return;
    const ss = session.getState();
    const geom = currentGeometry();
    const layout = { offsetX: 0, offsetY: 0, width: 1000, height: 1000, rotation: geom.rotation };
    const ns = 'http://www.w3.org/2000/svg';
    const matching = aiTraceEvents.filter((ev) => (
      ev.targetKey === ss.targetKey
      && ev.runtimeInstance === ss.runtimeInstance
      && ev.scope === catalogStreamHandle?.initialState?.scope
      && String(ev.connectionGeneration) === String(ss.connectionGeneration)
      && (!ss.geometryRev || !ev.geometryRev || ev.geometryRev === ss.geometryRev)
    ));
    for (const ev of matching) {
      for (const step of (ev.steps || [])) {
        if (!Number.isFinite(step.x) || !Number.isFinite(step.y)) continue;
        const srcW = geom.sourceWidth || 1000;
        const srcH = geom.sourceHeight || 1000;
        const isNorm = String(ev.coordinateMode || '').includes('normalized');
        const nx = isNorm ? (step.x / 1000) * srcW : step.x;
        const ny = isNorm ? (step.y / 1000) * srcH : step.y;
        const p1 = nativePointToSurface(nx, ny, layout, geom);
        if ((step.kind === 'drag' || step.kind === 'swipe') && Number.isFinite(step.x2) && Number.isFinite(step.y2)) {
          const nx2 = isNorm ? (step.x2 / 1000) * srcW : step.x2;
          const ny2 = isNorm ? (step.y2 / 1000) * srcH : step.y2;
          const p2 = nativePointToSurface(nx2, ny2, layout, geom);
          const line = document.createElementNS(ns, 'line');
          line.setAttribute('x1', String(p1.uiX));
          line.setAttribute('y1', String(p1.uiY));
          line.setAttribute('x2', String(p2.uiX));
          line.setAttribute('y2', String(p2.uiY));
          line.setAttribute('stroke', 'rgba(31,110,92,0.92)');
          line.setAttribute('stroke-width', '3');
          line.setAttribute('stroke-dasharray', '6 4');
          el.traceSvg.appendChild(line);
        }
        const dot = document.createElementNS(ns, 'circle');
        dot.setAttribute('cx', String(p1.uiX));
        dot.setAttribute('cy', String(p1.uiY));
        dot.setAttribute('r', '9');
        dot.setAttribute('fill', 'rgba(31,110,92,0.28)');
        dot.setAttribute('stroke', 'rgba(31,110,92,0.95)');
        dot.setAttribute('stroke-width', '2');
        el.traceSvg.appendChild(dot);
      }
    }
  }

  function renderModals() {
    const vm = picker.getViewModel();
    const showCandidates = Boolean(vm.pendingCandidates);
    const showForm = Boolean(vm.activeTransientForm);
    el.modalBackdrop.hidden = !showCandidates && !showForm;
    if (!showCandidates && !showForm) return;

    el.modalBody.replaceChildren();
    el.modalFoot.replaceChildren();

    if (showCandidates) {
      const { targetKey, targetLabel, candidates } = vm.pendingCandidates;
      el.modalTitle.textContent = isZh()
        ? `显式绑定 UU 窗口 · ${targetLabel}`
        : `Explicitly Bind UU Window · ${targetLabel}`;
      const hint = document.createElement('p');
      hint.className = 'modal-hint';
      hint.textContent = isZh()
        ? `目标 ${targetKey} 检测到多个活跃窗口候选。请对照真实缩略图手动确认绑定，系统绝不自动猜测首窗。`
        : `Multiple candidate windows detected for ${targetKey}. Select the matching live thumbnail to bind explicitly — never auto-selected.`;
      el.modalBody.appendChild(hint);

      const grid = document.createElement('div');
      grid.className = 'candidate-grid';
      for (const c of candidates) {
        const card = document.createElement('button');
        card.type = 'button';
        card.className = 'candidate-card';
        const img = document.createElement('img');
        img.className = 'candidate-thumb';
        img.src = c.thumbnailDataUrl || '';
        img.alt = c.title || c.sessionId;
        const title = document.createElement('div');
        title.className = 'candidate-title';
        title.textContent = c.title || c.sessionId;
        const meta = document.createElement('div');
        meta.className = 'candidate-meta';
        meta.textContent = `HWND ${c.hwnd || c.sessionId} · ${c.width}×${c.height}`;
        card.append(img, title, meta);
        card.addEventListener('click', () => {
          void picker.confirmCandidateBind(c.sessionId);
        });
        grid.appendChild(card);
      }
      el.modalBody.appendChild(grid);

      const cancelBtn = document.createElement('button');
      cancelBtn.type = 'button';
      cancelBtn.className = 'btn';
      cancelBtn.textContent = isZh() ? '取消' : 'Cancel';
      cancelBtn.addEventListener('click', () => picker.closeCandidateBindModal());
      el.modalFoot.appendChild(cancelBtn);
      return;
    }

    if (showForm) {
      const formSpec = vm.activeTransientForm;
      const isAndroid = formSpec.kind === 'android_wireless' || formSpec.kind === 'android_pair';
      const activeMode = isAndroid
        ? (formSpec.mode === 'connect' ? 'connect' : 'pair')
        : (formSpec.mode === 'pve' ? 'pve' : 'vnc');

      el.modalTitle.textContent = isAndroid
        ? (isZh() ? 'Android 无线配对 / 连接' : 'Android Wireless Pair / Connect')
        : (activeMode === 'pve'
          ? (isZh() ? 'Proxmox VE 虚拟机连接' : 'Proxmox VE VM Connection')
          : (isZh() ? 'VNC 桌面连接' : 'VNC Desktop Connection'));

      if (formSpec.errorMessage) {
        const errBox = document.createElement('div');
        errBox.className = 'modal-error';
        errBox.setAttribute('role', 'alert');
        errBox.textContent = formSpec.errorMessage;
        el.modalBody.appendChild(errBox);
      }

      const modeTabs = document.createElement('div');
      modeTabs.className = 'mode-tabs';
      const modes = isAndroid
        ? [
            { id: 'pair', label: isZh() ? '无线配对 (pair)' : 'Pair' },
            { id: 'connect', label: isZh() ? '直接连接 (connect)' : 'Connect' },
          ]
        : [
            { id: 'pve', label: 'PVE VM' },
            { id: 'vnc', label: 'VNC' },
          ];
      for (const m of modes) {
        const tabBtn = document.createElement('button');
        tabBtn.type = 'button';
        tabBtn.className = `mode-tab${activeMode === m.id ? ' active' : ''}`;
        tabBtn.textContent = m.label;
        tabBtn.addEventListener('click', () => picker.setTransientFormMode(m.id));
        modeTabs.appendChild(tabBtn);
      }
      el.modalBody.appendChild(modeTabs);

      const hint = document.createElement('p');
      hint.className = 'modal-hint';
      hint.textContent = isZh()
        ? '配对码与密码仅在内存中绑定本次会话提交并立即清空输入框，绝不写入 localStorage、URL 或磁盘。'
        : 'Pairing codes and passwords are bound in-memory to this request and cleared immediately — zero disk, URL, or storage persistence.';
      el.modalBody.appendChild(hint);

      const form = document.createElement('form');
      form.id = 'transientAuthForm';
      form.style.display = 'flex';
      form.style.flexDirection = 'column';
      form.style.gap = '10px';

      const makeField = (id, labelText, type, placeholder, defaultValue = '') => {
        const wrap = document.createElement('div');
        wrap.className = 'form-field';
        const lab = document.createElement('label');
        lab.htmlFor = id;
        lab.textContent = labelText;
        const inp = document.createElement('input');
        inp.id = id;
        inp.type = type;
        inp.placeholder = placeholder;
        inp.value = defaultValue;
        inp.autocomplete = 'off';
        wrap.append(lab, inp);
        form.appendChild(wrap);
        return inp;
      };

      const secretInputs = [];
      const fieldMap = {};
      if (isAndroid) {
        fieldMap.address = makeField(
          'taAddress',
          activeMode === 'pair'
            ? (isZh() ? '配对地址 (IP:Port)' : 'Pair Address (IP:Port)')
            : (isZh() ? 'ADB 无线连接地址 (IP:Port)' : 'ADB Connect Address (IP:Port)'),
          'text',
          activeMode === 'pair' ? '192.168.1.42:37123' : '192.168.1.42:5555',
        );
        if (activeMode === 'pair') {
          fieldMap.pairingCode = makeField('taPairCode', isZh() ? '6 位无线配对码' : '6-Digit Pairing Code', 'password', '••••••');
          secretInputs.push(fieldMap.pairingCode);
        }
      } else if (activeMode === 'pve') {
        const existingPve = String(formSpec.targetKey || '').startsWith('pve:')
          ? String(formSpec.targetKey).slice(4).split(':')
          : ['', ''];
        fieldMap.sshHost = makeField('taPveHost', isZh() ? 'PVE SSH 主机' : 'PVE SSH Host', 'text', 'pve-lab', existingPve[0] || '');
        fieldMap.vmid = makeField('taPveVmid', isZh() ? 'VMID' : 'VMID', 'text', '103', existingPve[1] || '');
        fieldMap.password = makeField('taPassword', isZh() ? '瞬时 Ticket/密码（可选）' : 'Transient Ticket / Password (optional)', 'password', '••••••••');
        secretInputs.push(fieldMap.password);
      } else {
        let defHost = '';
        let defPort = '5900';
        if (String(formSpec.targetKey || '').startsWith('vnc:')) {
          const rest = String(formSpec.targetKey).slice(4);
          const idx = rest.lastIndexOf(':');
          if (idx > 0) {
            defHost = rest.slice(0, idx);
            defPort = rest.slice(idx + 1) || '5900';
          } else {
            defHost = rest;
          }
        }
        fieldMap.host = makeField('taHost', isZh() ? 'VNC 主机' : 'VNC Host', 'text', '127.0.0.1', defHost);
        fieldMap.port = makeField('taPort', isZh() ? '端口' : 'Port', 'text', '5900', defPort);
        fieldMap.sshHost = makeField('taSshHost', isZh() ? 'SSH 隧道主机（可选）' : 'SSH Tunnel Host (optional)', 'text', 'bastion');
        fieldMap.password = makeField('taPassword', isZh() ? '瞬时 VNC 密码（零持久化）' : 'Transient VNC Password (memory-only)', 'password', '••••••••');
        secretInputs.push(fieldMap.password);
      }

      el.modalBody.appendChild(form);

      const cancelBtn = document.createElement('button');
      cancelBtn.type = 'button';
      cancelBtn.className = 'btn';
      cancelBtn.textContent = isZh() ? '取消' : 'Cancel';
      cancelBtn.addEventListener('click', () => {
        for (const s of secretInputs) s.value = '';
        picker.closeTransientForm();
      });

      const submitBtn = document.createElement('button');
      submitBtn.type = 'button';
      submitBtn.className = 'btn primary';
      submitBtn.textContent = isAndroid
        ? (activeMode === 'pair' ? (isZh() ? '提交配对' : 'Pair') : (isZh() ? '连接手机' : 'Connect'))
        : (activeMode === 'pve' ? (isZh() ? '连接 PVE VM' : 'Connect PVE VM') : (isZh() ? '连接 VNC' : 'Connect VNC'));
      submitBtn.addEventListener('click', () => {
        const fields = { targetKey: formSpec.targetKey || '' };
        for (const [k, inp] of Object.entries(fieldMap)) fields[k] = inp.value;
        void picker.submitTransientForm({ kind: formSpec.kind, mode: activeMode, fields, secretInputEls: secretInputs });
      });

      el.modalFoot.append(cancelBtn, submitBtn);
    }
  }

  function renderAll() {
    layoutStage();
    renderHeaderAndContext();
    renderLostBanner();
    renderPicker();
    renderModals();
    renderTelemetry();
  }

  // ── Event Bindings ────────────────────────────────────────────────────────
  el.targetTrigger.addEventListener('click', () => {
    pickerOpen = !pickerOpen;
    renderPicker();
    if (pickerOpen) el.pickerSearch.focus();
  });

  el.pickerSearch.addEventListener('input', () => {
    picker.setSearchQuery(el.pickerSearch.value);
  });

  el.addAndroidBtn.addEventListener('click', () => {
    pickerOpen = false;
    picker.openTransientForm('android_wireless', null, { mode: 'pair' });
  });

  el.addVncBtn.addEventListener('click', () => {
    pickerOpen = false;
    picker.openTransientForm('remote_desktop', null, { mode: 'pve' });
  });

  el.modalCloseBtn.addEventListener('click', () => {
    picker.closeCandidateBindModal();
    picker.closeTransientForm();
  });

  el.connToggleBtn.addEventListener('click', () => {
    const rec = picker.getViewModel().selectedRecord;
    if (!rec) return;
    const phase = rec.connection?.phase;
    const op = phase === 'detached' ? 'connect' : (phase === 'lost' ? 'reconnect' : 'disconnect');
    void picker.triggerRowAction(rec.key, op);
  });

  el.takeoverBtn.addEventListener('click', () => {
    void controlBadge.triggerPrimaryControl().catch((err) => {
      const selKey = picker.getViewModel().selectedKey || '';
      const reason = err?.message || String(err);
      actionNotice = {
        kind: 'takeover',
        targetKey: selKey,
        code: 'takeover_error',
        message: reason,
        retryAction: () => {
          void controlBadge.triggerPrimaryControl();
        },
      };
      renderLostBanner();
    });
  });

  el.estopBtn.addEventListener('click', () => {
    void controlBadge.triggerEmergencyStop();
  });

  el.lostReconnectBtn.addEventListener('click', () => {
    if (actionNotice && typeof actionNotice.retryAction === 'function' && el.lostBanner.dataset.noticeKind !== 'lost') {
      actionNotice.retryAction();
      return;
    }
    const selKey = picker.getViewModel().selectedKey;
    if (!selKey) return;
    if (runtimeCapabilities.lifecycle) {
      void picker.triggerRowAction(selKey, 'reconnect').then((res) => {
        if (res?.ok !== false && liveEnabled) void session.open(selKey);
      });
    } else if (liveEnabled) {
      void session.open(selKey);
    }
  });

  el.gridBtn.addEventListener('click', () => {
    gridVisible = !gridVisible;
    el.gridBtn.classList.toggle('active', gridVisible);
    el.gridSvg.toggleAttribute('hidden', !gridVisible);
  });

  if (el.traceBtn) {
    el.traceBtn.addEventListener('click', () => {
      traceVisible = !traceVisible;
      el.traceBtn.classList.toggle('active', traceVisible);
      renderAiTraceOverlay();
    });
  }

  function syncPlayback() {
    if (disposed || revoked) return;
    const paused = !panelVisible || !liveEnabled;
    if (!paused && !standaloneNotice && catalogSnapshot) {
      const { selectedKey, pendingSelectKey } = picker.getViewModel();
      const ss = session.getState();
      if (selectedKey && !pendingSelectKey && ss.phase !== 'closed') {
        // Retire a stale stream before sending resume to its handle.
        if (selectedKey !== ss.targetKey) void session.switchTarget(selectedKey);
        else if (!ss.hasActiveStream && !ss.opening) void session.open(selectedKey);
      }
    }
    session.setPaused(paused);
  }

  el.liveBtn.addEventListener('click', () => {
    liveEnabled = !liveEnabled;
    el.liveBtn.classList.toggle('active', liveEnabled);
    syncPlayback();
  });

  el.refreshBtn.addEventListener('click', () => {
    session.requestKeyframe('manual_refresh');
    void refreshCatalog();
  });

  function surfaceCoordsFromEvent(ev) {
    // Measure the INNER canvas (excluding .device-frame border, e.g. 4px phone bezel)
    const box = el.screenCanvas.getBoundingClientRect();
    return {
      uiX: ev.clientX - box.left,
      uiY: ev.clientY - box.top,
      layout: { offsetX: 0, offsetY: 0, width: box.width, height: box.height, rotation: activeLayout.rotation },
      geometry: currentGeometry(),
    };
  }

  el.screenSurface.addEventListener('pointerdown', (ev) => {
    el.screenSurface.focus();
    const { uiX, uiY, layout, geometry } = surfaceCoordsFromEvent(ev);
    const button = ev.button === 2 ? 'right' : (ev.button === 1 ? 'middle' : 'left');
    const res = inputRouter.handlePointerDown({ pointerId: ev.pointerId, uiX, uiY, button, layout, geometry });
    if (res.accepted) {
      try { el.screenSurface.setPointerCapture?.(ev.pointerId); } catch {}
    }
  });

  el.screenSurface.addEventListener('pointermove', (ev) => {
    const { uiX, uiY, layout, geometry } = surfaceCoordsFromEvent(ev);
    const pt = surfacePointToNative(uiX, uiY, layout, geometry);
    if (pt.inside) {
      el.coordReadout.textContent = `norm ${pt.norm1000X},${pt.norm1000Y} · px ${Math.round(pt.nativeX)},${Math.round(pt.nativeY)}`;
    } else {
      el.coordReadout.textContent = '--';
    }
    inputRouter.handlePointerMove({ pointerId: ev.pointerId, uiX, uiY, layout, geometry });
  });

  el.screenSurface.addEventListener('pointerup', (ev) => {
    try { el.screenSurface.releasePointerCapture?.(ev.pointerId); } catch {}
    const { uiX, uiY, layout, geometry } = surfaceCoordsFromEvent(ev);
    inputRouter.handlePointerUp({ pointerId: ev.pointerId, uiX, uiY, layout, geometry });
  });

  el.screenSurface.addEventListener('pointercancel', (ev) => {
    try { el.screenSurface.releasePointerCapture?.(ev.pointerId); } catch {}
    inputRouter.handlePointerCancel({ pointerId: ev.pointerId, reason: 'pointer_cancel' });
  });

  el.screenSurface.addEventListener('wheel', (ev) => {
    const { uiX, uiY, layout, geometry } = surfaceCoordsFromEvent(ev);
    const { deltaX, deltaY } = normalizeWheelDelta(ev);
    const res = inputRouter.handleWheel({ uiX, uiY, deltaX, deltaY, layout, geometry });
    if (res.accepted) ev.preventDefault();
  }, { passive: false });

  el.screenSurface.addEventListener('compositionstart', () => {
    inputRouter.handleCompositionStart();
  });

  el.screenSurface.addEventListener('compositionend', (ev) => {
    const res = inputRouter.handleCompositionEnd(ev.data || '');
    if (res.accepted) ev.preventDefault();
  });

  el.screenSurface.addEventListener('keydown', (ev) => {
    const res = inputRouter.handleKeyDown({ key: ev.key, code: ev.code, isComposing: Boolean(ev.isComposing) });
    if (res.accepted) ev.preventDefault();
  });

  el.screenSurface.addEventListener('keyup', (ev) => {
    inputRouter.handleKeyUp({ key: ev.key, code: ev.code, isComposing: Boolean(ev.isComposing) });
  });

  const onWindowBlur = () => {
    inputRouter.releaseAllActiveInputs('window_blur');
  };
  el.screenSurface.addEventListener('blur', onWindowBlur);
  const onWindowKeyDown = (ev) => {
    if (ev.key === 'Escape' && pickerOpen) {
      pickerOpen = false;
      renderPicker();
    }
  };
  const onWindowResize = () => layoutStage();

  window.addEventListener('blur', onWindowBlur);
  window.addEventListener('keydown', onWindowKeyDown);
  window.addEventListener('resize', onWindowResize);

  async function refreshCatalog() {
    if (typeof transport.isStandalone === 'function' && transport.isStandalone()) {
      standaloneNotice = isZh()
        ? '请在 Kiki 工作区宿主内打开 Dive Preview（未连接到真实宿主桥接）。'
        : 'Open Dive Preview inside the Kiki host workspace (no host bridge connected).';
      renderAll();
      return;
    }
    const revision = session.getState().selectionRev;
    const res = await transport.call('state', { fast: true }).catch((err) => ({ ok: false, code: err?.code || 'state_error', message: err?.message || String(err) }));
    if (disposed || revoked || revision !== session.getState().selectionRev) return;
    if (!res || res.ok === false) {
      const reason = res?.message || res?.detail || res?.error || res?.code || (isZh() ? '无法读取后端状态' : 'state_refresh_failed');
      actionNotice = {
        kind: 'state',
        targetKey: picker.getViewModel().selectedKey || '',
        code: res?.code || res?.error || 'state_failed',
        message: reason,
        retryAction: () => {
          void refreshCatalog();
        },
      };
      el.coordReadout.textContent = isZh() ? `状态异常 · ${reason}` : `State error · ${reason}`;
      renderAll();
      return res || { ok: false, message: reason };
    }
    standaloneNotice = null;
    if (actionNotice?.kind === 'state') {
      actionNotice = null;
    }
    if (res.capabilities && typeof res.capabilities === 'object') {
      runtimeCapabilities = {
        emergencyStop: Boolean(res.capabilities.emergencyStop),
        lifecycle: Boolean(res.capabilities.lifecycle),
        windowRescue: Boolean(res.capabilities.windowRescue),
      };
      picker.setLifecycleSupported(runtimeCapabilities.lifecycle);
    }
    if (res.snapshot && Array.isArray(res.snapshot.records)) {
      catalogSnapshot = res.snapshot;
      emergencyLatched = Boolean(res.snapshot.emergency_latched);
      inputRouter.setControlState({ emergencyLatched });
      picker.applySnapshot(res.snapshot);
      const vm = picker.getViewModel();
      const nextKey = vm.selectedKey;
      const currentSessionKey = session.getState().targetKey;
      const nextRec = vm.selectedRecord;
      if (nextRec?.control?.policy && (!currentSessionKey || nextKey === currentSessionKey)) {
        inputRouter.setBinding({ supportsSoftTakeover: Boolean(nextRec.control.policy.last_actor_wins) });
      }
      const sessionState = session.getState();
      // Reconcile external selection changes (e.g. dive_targets select or Refresh) so header,
      // video stream, pointer/keyboard router, and contextual nav buttons stay locked to one target.
      if (vm.pendingSelectKey || !panelVisible) return;
      if (nextKey && currentSessionKey && nextKey !== currentSessionKey) {
        await session.switchTarget(nextKey);
      } else if (
        nextKey
        && liveEnabled
        && !sessionState.hasActiveStream
        && !sessionState.opening
        && sessionState.phase !== 'lost'
        && sessionState.phase !== 'closed'
      ) {
        await session.open(nextKey);
      }
    }
  }

  function scheduleCatalogRecovery() {
    if (disposed || revoked || reconnectTimer) return;
    catalogSnapshot = null;
    session.freezeSelection();
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      void openCatalogSubscription();
    }, reconnectDelay);
    reconnectDelay = Math.min(2000, reconnectDelay * 2);
  }

  function applyCatalogEvent(event) {
    if (!catalogSnapshot && !event.snapshot) return;
    if (event.kind === 'reset') catalogSnapshot = event.snapshot;
    else {
      if (event.rev !== undefined && BigInt(event.rev) <= BigInt(catalogSnapshot.rev ?? 0)) return;
      const snap = catalogSnapshot;
      snap.rev = event.rev;
      if (event.kind === 'selection') snap.selected = event.selected;
      if (event.kind === 'emergency') {
        snap.emergency_epoch = event.epoch;
        snap.emergency_latched = event.latched;
      }
      if (event.kind === 'remove') snap.records = snap.records.filter(rec => rec.key !== event.key);
      if (event.kind === 'upsert') {
        const i = snap.records.findIndex(rec => rec.key === event.record.key);
        snap.records[i < 0 ? snap.records.length : i] = event.record;
      }
    }
    emergencyLatched = Boolean(catalogSnapshot.emergency_latched);
    inputRouter.setControlState({ emergencyLatched });
    const vm = picker.applySnapshot(catalogSnapshot);
    const state = session.getState();
    if (!vm.pendingSelectKey && liveEnabled && !state.pausedByUser && vm.selectedKey &&
        (event.kind === 'reset' || vm.selectedKey !== state.targetKey)) void session.switchTarget(vm.selectedKey);
    renderAll();
  }

  async function openCatalogSubscription() {
    if (typeof transport.openCatalogStream !== 'function') return null;
    if (catalogStreamHandle) return catalogStreamHandle;
    try {
      const opened = await transport.openCatalogStream({}, {
        onEvent(msg) {
          if (!msg || typeof msg !== 'object') return;
          if (msg.type === 'emergency') {
            emergencyUnconfirmed = false;
            emergencyLatched = Boolean(msg.latched ?? msg.emergencyLatched);
            inputRouter.setControlState({ emergencyLatched });
            renderHeaderAndContext();
            renderLostBanner();
            return;
          }
          if (msg.type === 'aiActionTrace') {
            aiTraceEvents.push(msg);
            if (aiTraceEvents.length > (options.traceLimit ?? 24)) aiTraceEvents.shift();
            renderAiTraceOverlay();
            return;
          }
          if (msg.type === 'browserSources' && Array.isArray(msg.sources)) {
            picker.setBrowserSources(msg.sources);
            return;
          }
          if (msg.type === 'scopeRevoked') {
            revoked = true;
            session.freezeSelection();
            catalogStreamHandle?.close();
            catalogStreamHandle = null;
          } else if (msg.type === 'runtimeRestarted' || msg.type === 'catalogDisconnected') {
            catalogSnapshot = null;
            session.freezeSelection();
          } else if (msg.type === 'catalogSnapshot') {
            applyCatalogEvent({ kind: 'reset', snapshot: msg.snapshot });
          } else if (msg.type === 'catalogEvent' && msg.event) {
            applyCatalogEvent(msg.event);
          }
        },
        onClose(reason, code) {
          if (code === 4003) { revoked = true; session.freezeSelection(); }
          catalogStreamHandle = null;
          scheduleCatalogRecovery();
        },
      });
      if (disposed || revoked) return opened.close();
      catalogStreamHandle = opened;
      reconnectDelay = 100;
      if (opened.initialState?.snapshot) {
        runtimeCapabilities = opened.initialState.capabilities;
        picker.setLifecycleSupported(runtimeCapabilities.lifecycle);
        applyCatalogEvent({ kind: 'reset', snapshot: opened.initialState.snapshot });
      }
      return catalogStreamHandle;
    } catch {
      catalogStreamHandle = null;
      scheduleCatalogRecovery();
      return null;
    }
  }

  async function boot() {
    el.gridBtn.classList.toggle('active', gridVisible);
    el.gridSvg.toggleAttribute('hidden', !gridVisible);
    if (el.traceBtn) el.traceBtn.classList.toggle('active', traceVisible);
    if (el.traceSvg) el.traceSvg.toggleAttribute('hidden', !traceVisible);
    el.liveBtn.classList.toggle('active', liveEnabled);

    if (typeof transport.isStandalone !== 'function' || !transport.isStandalone()) {
      await openCatalogSubscription();
    }
    if (!catalogSnapshot) await refreshCatalog();
    const vm = picker.getViewModel();
    const ss = session.getState();
    if (
      !standaloneNotice
      && panelVisible
      && liveEnabled
      && vm.selectedKey
      && !ss.hasActiveStream
      && !ss.opening
      && ss.phase !== 'lost'
      && ss.phase !== 'closed'
    ) {
      await session.open(vm.selectedKey);
    }
    renderAll();
  }

  void boot();

  return {
    picker,
    session,
    frameSink,
    inputRouter,
    controlBadge,
    transport,
    inputStreamQueue,
    refreshCatalog,
    renderAll,
    dispose() {
      disposed = true;
      clearTimeout(reconnectTimer);
      el.screenSurface.removeEventListener('blur', onWindowBlur);
      window.removeEventListener('blur', onWindowBlur);
      window.removeEventListener('keydown', onWindowKeyDown);
      window.removeEventListener('resize', onWindowResize);
      catalogStreamHandle?.close?.();
      catalogStreamHandle = null;
      closeInput();
      session.close();
      frameSink.dispose();
      transport.dispose?.();
    },
  };
}
