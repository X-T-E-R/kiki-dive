/**
 * Production Transport Adapter for Unified Dive Preview (`kiki.panel.v1`).
 *
 * Separates reliable control RPC (`postMessage`) from degradable binary media streams
 * (`MessageChannel` port), supporting both `dive.screen.v2` and transitional legacy
 * `kiki-dive-png-stream-v1` without bundling any simulated/mock harness.
 */

import {
  SCREEN_V2_PROTOCOL,
  encodeControlMessage,
} from './wire-v2.mjs';

const PANEL_CHANNEL = 'kiki.panel.v1';
const DEFAULT_RPC_TIMEOUT_MS = 20_000;
const DEFAULT_STREAM_OPEN_TIMEOUT_MS = 15_000;

/**
 * Kiki plugin iframe transport (`kiki.panel.v1` postMessage RPC + MessagePort stream).
 */
export function createKikiPanelTransport({
  windowObj = typeof window !== 'undefined' ? window : null,
  parentObj = typeof window !== 'undefined' ? window.parent : null,
  onPresentation = null,
  onVisibility = null,
  onControlError = null,
  timeoutMs = DEFAULT_RPC_TIMEOUT_MS,
  streamOpenTimeoutMs = DEFAULT_STREAM_OPEN_TIMEOUT_MS,
} = {}) {
  let seq = 0;
  let parentOrigin = '';
  let ready = false;
  let disposed = false;
  const pending = new Map();

  function isStandalone() {
    if (ready) return false;
    if (!parentObj || typeof parentObj.postMessage !== 'function') return true;
    if (windowObj && parentObj === windowObj) return true;
    return false;
  }

  function onMessage(event) {
    if (disposed || !event) return;
    if (parentObj && event.source !== parentObj) return;
    const data = event.data;
    if (!data || data.channel !== PANEL_CHANNEL) return;
    if (parentOrigin && typeof event.origin === 'string' && event.origin && event.origin !== parentOrigin) return;
    if (!parentOrigin && data.kind === 'init' && typeof event.origin === 'string' && event.origin && event.origin !== 'null') {
      parentOrigin = event.origin;
    }

    if (data.kind === 'init') {
      ready = true;
      onPresentation?.(data.presentation || data);
      onVisibility?.(data.visible !== false);
      return;
    }
    if (data.kind === 'presentation' || data.kind === 'theme') {
      onPresentation?.(data.presentation || data);
      return;
    }
    if (data.kind === 'visibility') {
      onVisibility?.(data.visible !== false);
      return;
    }
    if (data.kind === 'response') {
      const entry = pending.get(data.id);
      if (!entry) {
        if (event.ports?.[0]) {
          try {
            event.ports[0].postMessage({ __kikiStreamControl: 'close' });
            event.ports[0].close();
          } catch {}
        }
        return;
      }
      pending.delete(data.id);
      if (entry.timer !== null) clearTimeout(entry.timer);
      if (data.ok === true) {
        entry.resolve(entry.withPort ? { result: data.result, port: event.ports?.[0] || null } : data.result);
      } else {
        const msg = typeof data.error === 'string' ? data.error : (data.error?.message || 'Bridge error');
        entry.reject(new Error(msg));
      }
    }
  }

  windowObj?.addEventListener?.('message', onMessage);

  function request(method, payload = {}, { withPort = false, reqTimeoutMs = timeoutMs } = {}) {
    if (disposed) return Promise.reject(new Error('Transport disposed'));
    if (isStandalone()) return Promise.reject(new Error('Standalone preview mode (no Kiki host bridge)'));
    const id = ++seq;
    const targetOrigin = !parentOrigin || parentOrigin === 'null' ? '*' : parentOrigin;
    return new Promise((resolve, reject) => {
      const timer = reqTimeoutMs > 0
        ? setTimeout(() => {
            if (!pending.has(id)) return;
            pending.delete(id);
            reject(new Error(`RPC timeout (${method})`));
          }, reqTimeoutMs)
        : null;
      pending.set(id, { resolve, reject, timer, withPort });
      try {
        parentObj.postMessage({ channel: PANEL_CHANNEL, kind: 'request', id, method, ...payload }, targetOrigin);
      } catch (err) {
        pending.delete(id);
        if (timer !== null) clearTimeout(timer);
        reject(err);
      }
    });
  }

  return {
    kind: 'kiki-panel',
    isStandalone,

    async call(action, args = {}) {
      return request('plugin.call', { action, args });
    },

    async openScreenStream(offer, { onControl, onBinary, onClose } = {}) {
      const { result, port } = await request('plugin.openStream', {
        stream: 'screen',
        args: {
          protocol: SCREEN_V2_PROTOCOL,
          headerFormat: 'epoch-u32-v2',
          targetId: offer.targetId,
          offers: offer.offers,
          ...(offer.maxEdge !== undefined ? { maxWidth: offer.maxEdge } : {}),
          ...(offer.fps !== undefined ? { fps: offer.fps } : {}),
          ...(offer.bitrate !== undefined ? { bitrate: offer.bitrate } : {}),
        },
      }, { withPort: true, reqTimeoutMs: streamOpenTimeoutMs });

      if (!port) throw new Error('Host did not provide screen stream port');
      let closed = false;
      const close = () => {
        if (closed) return;
        closed = true;
        try {
          port.postMessage({ __kikiStreamControl: 'close' });
          port.close();
        } catch {}
      };

      port.onmessage = (ev) => {
        const d = ev?.data;
        if (d instanceof ArrayBuffer || ArrayBuffer.isView(d)) {
          onBinary?.(d);
          return;
        }
        if (typeof d === 'string') {
          onControl?.(d);
          return;
        }
        if (d && typeof d === 'object' && d.__kikiStreamEvent === 'close') {
          closed = true;
          onClose?.(d.reason || 'closed');
        }
      };
      port.start?.();

      const supportsV2 = result?.protocol === SCREEN_V2_PROTOCOL;
      const negotiatedHeaderFormat = supportsV2
        ? 'dive.screen.v2'
        : (result?.headerFormat === 'epoch-u32-v2' ? 'epoch-u32-v2' : 'v1');

      return {
        supportsInPlaceBind: supportsV2 || negotiatedHeaderFormat === 'epoch-u32-v2',
        headerFormat: negotiatedHeaderFormat,
        initialReady: {
          subscriptionId: result?.subscriptionId || `panel-${Date.now()}`,
          targetKey: result?.targetKey || result?.targetId || offer.targetId,
          epoch: result?.epoch ?? 0,
          headerFormat: negotiatedHeaderFormat,
          actualCodec: result?.actualCodec || (supportsV2 ? 'h264-annexb' : 'jpeg'),
          geometry: result?.geometry || (result?.width && result?.height
            ? {
                rev: 1,
                source_px: [result.width, result.height],
                sourceWidth: result.width,
                sourceHeight: result.height,
                contentRect: { x: 0, y: 0, width: result.width, height: result.height },
                rotation: 0,
              }
            : null),
          control: result?.control || {
            holder: result?.takeoverActive ? 'human' : 'free',
            kind: result?.takeoverActive ? 'manual_lock' : 'soft',
            epoch: 0,
          },
        },
        sendControl(msg) {
          if (closed) return { ok: false, error: 'stream_closed' };
          try {
            if (!supportsV2 && msg.type === 'bind') {
              const targetEpoch = msg.expectedEpoch ?? msg.selectionRev;
              port.postMessage(JSON.stringify({ type: 'selectTarget', targetId: msg.target, epoch: targetEpoch }));
            } else if (!supportsV2 && msg.type === 'pause') {
              port.postMessage(JSON.stringify({ type: 'setPaused', paused: msg.paused }));
            } else if (!supportsV2 && msg.type === 'requestKeyframe') {
              port.postMessage(JSON.stringify({ type: 'nudgeFrame' }));
            } else {
              port.postMessage(encodeControlMessage(msg));
            }
            return { ok: true };
          } catch (err) {
            onControlError?.(err, msg);
            return { ok: false, error: err?.message || String(err) };
          }
        },
        close,
      };
    },

    dispose() {
      disposed = true;
      windowObj?.removeEventListener?.('message', onMessage);
      for (const [, entry] of pending) {
        if (entry.timer !== null) clearTimeout(entry.timer);
        entry.reject(new Error('Transport disposed'));
      }
      pending.clear();
    },
  };
}
