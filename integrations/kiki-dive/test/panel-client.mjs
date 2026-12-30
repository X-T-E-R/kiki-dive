import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';

export const panelContext = { origin: 'panel', panelId: 'preview', panelInstanceId: 'preview-1', generation: '1' };

// For action translator unit tests whose device fixture has no video producer.
export function screenFixture({ binding }) {
  let ready = true;
  const eof = Promise.withResolvers();
  return {
    next() {
      if (!ready) return eof.promise;
      ready = false;
      return Promise.resolve({ done: false, value: { frame: 'ready', payload: {
        subscription_id: randomUUID(), binding, epoch: 1, actual_codec: 'jpeg',
      } } });
    },
    close() { eof.resolve({ done: true }); },
  };
}

export async function inputClient(service, context = panelContext, screen = null, targetId = 'local:primary') {
  const pending = new Map();
  const controller = new AbortController();
  const session = {
    signal: controller.signal,
    sendBinary() {},
    sendText(msg) {
      if (msg.type !== 'inputAck') return;
      const resolve = pending.get(msg.seq);
      assert.ok(resolve, `unexpected ack ${msg.seq}`);
      pending.delete(msg.seq);
      resolve({ ...msg, code: msg.error?.code, message: msg.error?.message });
    },
  };
  const view = screen || await service.openPanelStream('screen', { targetId, offers: ['jpeg'], awaitClientReady: true }, session, context);
  const { bindingRef } = view.result;
  assert.ok(bindingRef, 'screen must issue an input binding');
  const input = await service.openPanelStream('input', { bindingRef, targetId }, session, context);
  let seq = 0;
  return {
    input, view,
    send(envelope, ref = bindingRef) {
      const current = ++seq;
      const { resolve, promise } = Promise.withResolvers();
      pending.set(current, resolve);
      input.onText(JSON.stringify({ type: 'humanAction', seq: current, bindingRef: ref,
        kind: envelope.kind, gestureId: envelope.gestureId, phase: envelope.gesturePhase,
        payload: { inputEnvelope: envelope } }));
      return promise;
    },
    close() { controller.abort(); },
  };
}
