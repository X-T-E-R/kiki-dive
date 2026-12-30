import assert from 'node:assert/strict';
import { RECT_RAW_RGBA, packRectV1Payload } from '../preview/frame-sink.mjs';
import { mountDivePreviewShell } from '../preview/preview-shell.mjs';
import { MEDIA_FLAGS, encodeMediaFrameV2 } from '../preview/wire-v2.mjs';

export function makeDom() {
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
}

export function mountPanelBridge(t, openStream) {
  const { rootEl, makeFakeEl } = makeDom();
  const prevDoc = globalThis.document;
  const prevWin = globalThis.window;
  const win = new EventTarget();
  const post = (data, ports = []) => win.dispatchEvent(Object.assign(new Event('message'), {
    source: win.parent, data: { channel: 'kiki.panel.v1', ...data }, ports,
  }));
  win.parent = { postMessage({ stream, args, id }) {
    const { port1, port2 } = new MessageChannel();
    t.after(() => { port1.close(); port2.close(); });
    Promise.resolve(openStream(stream, args, port2)).then(
      result => post({ kind: 'response', id, ok: true, result }, [port1]),
      error => post({ kind: 'response', id, ok: false, error: error.message }),
    );
  } };
  globalThis.window = win;
  globalThis.document = { documentElement: makeFakeEl('html'), createElement: tag => makeFakeEl(tag),
    createElementNS: (_, tag) => makeFakeEl(tag), addEventListener() {}, removeEventListener() {} };
  const shell = mountDivePreviewShell(rootEl);
  t.after(() => { shell.dispose(); globalThis.document = prevDoc; globalThis.window = prevWin; });
  post({ kind: 'init', visible: true });
  return { shell, post, state: shell.session.getState };
}

export async function mountPanelStreams(t) {
  const records = ['local:primary', 'local:monitor-1'].map(key => ({ key, kind: 'local_display', connection: { phase: 'ready' } }));
  const snapshot = { selected: records[0].key, records, rev: 1 };
  const screens = [];
  let catalog;
  const { shell, post, state } = mountPanelBridge(t, (stream, args, port) => {
    if (stream === 'catalog') {
      catalog = port;
      return { snapshot: structuredClone(snapshot), capabilities: { watch: true } };
    }
    assert.equal(stream, 'screen');
    screens.push({ port, key: args.targetId });
    return { protocol: 'dive.screen.v2', epoch: 1, actualCodec: 'rect-v1' };
  });
  await t.waitFor(() => assert.ok(state().hasActiveStream));
  assert.equal(screens[0].key, snapshot.selected);
  async function present(screen, rgba) {
    screen.port.postMessage(encodeMediaFrameV2({ kind: 'rect-v1', epoch: 1, seq: 1, flags: MEDIA_FLAGS.FULL_FRAME },
      packRectV1Payload({ flags: 5, frameSeq: 1, fbWidth: 1, fbHeight: 1, rects: [{ encoding: RECT_RAW_RGBA, x: 0, y: 0, width: 1, height: 1, data: rgba }] })));
    await t.waitFor(() => assert.equal(state().phase, 'streaming'));
    assert.deepEqual([...shell.frameSink.getRectFramebuffer().rgba], [...rgba]);
  }
  return { shell, snapshot, screens, state, catalog, post, present };
}
