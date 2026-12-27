/**
 * Test-only Dive Preview host harness for offline visual QC and browser tests.
 *
 * Strictly lives under `test/` and is NEVER imported by `preview/*` or bundled
 * into production `panel.html`. Drives the real built `panel.html` through its
 * genuine `kiki.panel.v1` postMessage + MessageChannel protocol when hosted in
 * an iframe, or can be passed via `options.transport` in unit tests.
 */

import {
  MEDIA_FLAGS,
  encodeControlMessage,
  encodeMediaFrameV2,
} from '../preview/wire-v2.mjs';

export function buildDemoCatalogRecords() {
  return [
    {
      key: 'local:primary',
      aliases: ['\\\\.\\DISPLAY1'],
      kind: 'local_display',
      label: 'Primary Display (4K)',
      presence: 'online',
      saved: true,
      connection: { phase: 'ready', generation: 1, transport: 'native-desktop' },
      caps: { supported: ['observe', 'input', 'windows'], usable: ['observe', 'input', 'windows'] },
      geometry: { rev: 1, source_px: [3840, 2160], logical_px: [1920, 1080], content_rect: [0, 0, 3840, 2160], dpi: 2.0, rotation: 0 },
      control: { holder: 'free', kind: 'soft', epoch: 0, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: false } },
    },
    {
      key: 'uu-device:5900566',
      aliases: ['uu:5900566'],
      kind: 'remote_desktop',
      label: 'Demo MacBook Air',
      presence: 'online',
      saved: true,
      connection: { phase: 'ready', generation: 2, transport: 'uu-win32' },
      caps: { supported: ['observe', 'input', 'window_rescue'], usable: ['observe', 'input', 'window_rescue'] },
      geometry: { rev: 2, source_px: [2536, 1650], logical_px: [1268, 825], content_rect: [0, 0, 2536, 1650], dpi: 2.0, rotation: 0 },
      control: { holder: 'free', kind: 'soft', epoch: 0, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: false } },
    },
    {
      key: 'pve:pve-lab:103',
      aliases: [],
      kind: 'remote_desktop',
      label: 'demo-vm-xp',
      presence: 'online',
      saved: true,
      connection: { phase: 'ready', generation: 2, transport: 'pve-rfb' },
      caps: { supported: ['observe', 'input'], usable: ['observe', 'input'] },
      geometry: { rev: 1, source_px: [1024, 768], logical_px: [1024, 768], content_rect: [0, 0, 1024, 768], dpi: 1.0, rotation: 0 },
      control: { holder: 'free', kind: 'soft', epoch: 0, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: false } },
    },
    {
      key: 'v42:i-36c3b2b6:desktop',
      aliases: [],
      kind: 'remote_desktop',
      label: 'Shanghai Mac Mini (5K)',
      presence: 'online',
      saved: true,
      connection: { phase: 'ready', generation: 1, transport: 'v42' },
      caps: { supported: ['observe', 'input'], usable: ['observe', 'input'] },
      geometry: { rev: 1, source_px: [5120, 2880], logical_px: [2560, 1440], content_rect: [0, 0, 5120, 2880], dpi: 2.0, rotation: 0 },
      control: { holder: 'free', kind: 'soft', epoch: 0, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: false } },
    },
    {
      key: 'uu-device:7788990',
      aliases: [],
      kind: 'remote_desktop',
      label: 'Lab Render Node (Paired · Offline)',
      presence: 'paired',
      saved: true,
      connection: { phase: 'detached', generation: 0, transport: 'uu-win32' },
      caps: { supported: ['observe', 'input', 'window_rescue'], usable: [] },
      geometry: { rev: 1, source_px: [1280, 720], logical_px: [1280, 720], content_rect: [0, 0, 1280, 720], dpi: 1.0, rotation: 0 },
      control: { holder: 'free', kind: 'soft', epoch: 0, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: false } },
    },
    {
      key: 'phone:DEMO_PHONE_01',
      aliases: ['android:DEMO_PHONE_01'],
      kind: 'android_phone',
      label: 'Xiaomi 12S Ultra',
      presence: 'online',
      saved: true,
      connection: { phase: 'ready', generation: 3, transport: 'scrcpy-v4' },
      caps: { supported: ['observe', 'input', 'soft_takeover'], usable: ['observe', 'input', 'soft_takeover'] },
      geometry: { rev: 1, source_px: [1080, 2400], logical_px: [360, 800], content_rect: [0, 0, 1080, 2400], dpi: 3.0, rotation: 0 },
      control: { holder: 'agent', kind: 'soft', epoch: 4, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: true } },
    },
  ];
}

function renderSyntheticPngDataUrl(record, doc = globalThis.document) {
  const [sw, sh] = record.geometry?.source_px || [1280, 720];
  const scale = Math.min(1, 1280 / Math.max(sw, sh));
  const w = Math.max(240, Math.round(sw * scale));
  const h = Math.max(180, Math.round(sh * scale));
  const canvas = doc.createElement('canvas');
  canvas.width = w;
  canvas.height = h;
  const ctx = canvas.getContext('2d');

  if (record.kind === 'android_phone') {
    ctx.fillStyle = '#e7edf3';
    ctx.fillRect(0, 0, w, h);
    ctx.fillStyle = '#ffffff';
    ctx.fillRect(0, 0, w, Math.round(h * 0.14));
    ctx.fillStyle = '#181816';
    ctx.font = `600 ${Math.round(w * 0.042)}px sans-serif`;
    ctx.fillText('14:28', Math.round(w * 0.07), Math.round(h * 0.036));
    ctx.fillText('5G 92%', Math.round(w * 0.72), Math.round(h * 0.036));
    ctx.font = `700 ${Math.round(w * 0.058)}px sans-serif`;
    ctx.fillText(record.label, Math.round(w * 0.07), Math.round(h * 0.105));
    const cards = [
      ['Kiki Lab Sync', 'Wave 0b unified shell verified', '#1f6e5c'],
      ['Design Review', 'Single lost CTA & narrow header clean', '#2563eb'],
      ['Hardware Bridge', 'scrcpy v4 H.264 Annex-B NAL FSM', '#b45309'],
      ['Campus PVE', 'VM 103 demo-vm-xp RFB session', '#64748b'],
    ];
    cards.forEach(([title, sub, dot], idx) => {
      const y = Math.round(h * (0.17 + idx * 0.165));
      const ch = Math.round(h * 0.135);
      ctx.fillStyle = '#ffffff';
      ctx.fillRect(Math.round(w * 0.06), y, Math.round(w * 0.88), ch);
      ctx.fillStyle = dot;
      ctx.beginPath();
      ctx.arc(Math.round(w * 0.15), y + ch / 2, Math.round(w * 0.045), 0, Math.PI * 2);
      ctx.fill();
      ctx.fillStyle = '#181816';
      ctx.font = `600 ${Math.round(w * 0.042)}px sans-serif`;
      ctx.fillText(title, Math.round(w * 0.24), y + Math.round(ch * 0.44));
      ctx.fillStyle = '#6c6a63';
      ctx.font = `400 ${Math.round(w * 0.034)}px sans-serif`;
      ctx.fillText(sub, Math.round(w * 0.24), y + Math.round(ch * 0.72));
    });
  } else if (record.key.startsWith('pve:')) {
    ctx.fillStyle = '#3a6ea5';
    ctx.fillRect(0, 0, w, h);
    ctx.fillStyle = '#0a246a';
    ctx.fillRect(Math.round(w * 0.07), Math.round(h * 0.08), Math.round(w * 0.86), Math.round(h * 0.055));
    ctx.fillStyle = '#ffffff';
    ctx.font = `700 ${Math.round(w * 0.022)}px sans-serif`;
    ctx.fillText('Kaimu PDM Client — PVE VM 103 (1024x768 RFB)', Math.round(w * 0.085), Math.round(h * 0.118));
    ctx.fillStyle = '#ece9d8';
    ctx.fillRect(Math.round(w * 0.07), Math.round(h * 0.135), Math.round(w * 0.86), Math.round(h * 0.74));
    ctx.fillStyle = '#ffffff';
    ctx.fillRect(Math.round(w * 0.095), Math.round(h * 0.17), Math.round(w * 0.81), Math.round(h * 0.66));
    ctx.fillStyle = '#222222';
    ctx.font = `400 ${Math.round(w * 0.018)}px monospace`;
    ctx.fillText('Drawing Rev:  C-2026-0418-PDM', Math.round(w * 0.12), Math.round(h * 0.23));
    ctx.fillText('Transport:    RFB 3.8 + rect-v1 (CopyRect/Deflate)', Math.round(w * 0.12), Math.round(h * 0.28));
    ctx.fillText('Resolution:   1024 x 768 (4:3 aspect preserved)', Math.round(w * 0.12), Math.round(h * 0.33));
    ctx.fillStyle = '#245edb';
    ctx.fillRect(0, h - Math.round(h * 0.065), w, Math.round(h * 0.065));
    ctx.fillStyle = '#3c9d3c';
    ctx.fillRect(0, h - Math.round(h * 0.065), Math.round(w * 0.1), Math.round(h * 0.065));
    ctx.fillStyle = '#ffffff';
    ctx.font = `italic 700 ${Math.round(w * 0.02)}px sans-serif`;
    ctx.fillText('start', Math.round(w * 0.025), h - Math.round(h * 0.023));
  } else {
    ctx.fillStyle = '#f3f2ee';
    ctx.fillRect(0, 0, w, h);
    ctx.fillStyle = '#ffffff';
    ctx.fillRect(Math.round(w * 0.05), Math.round(h * 0.07), Math.round(w * 0.9), Math.round(h * 0.84));
    ctx.fillStyle = '#181816';
    ctx.font = `700 ${Math.round(w * 0.026)}px sans-serif`;
    ctx.fillText(`${record.label} (${sw}×${sh})`, Math.round(w * 0.08), Math.round(h * 0.15));
    ctx.fillStyle = '#1f6e5c';
    ctx.font = `400 ${Math.round(w * 0.018)}px monospace`;
    ctx.fillText('protocol: "dive.screen.v2"  // 32B Big-Endian header', Math.round(w * 0.08), Math.round(h * 0.25));
    ctx.fillStyle = '#33312d';
    ctx.fillText('arbiter:  cua-devices IPC v1 · zero cross-device bleed', Math.round(w * 0.08), Math.round(h * 0.31));
  }
  return canvas.toDataURL('image/png');
}

function dataUrlToBytes(dataUrl) {
  const b64 = dataUrl.split(',')[1] || '';
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i += 1) out[i] = bin.charCodeAt(i);
  return out;
}

/**
 * Create a test-only host simulator speaking `kiki.panel.v1` postMessage + MessageChannel
 * to a real `panel.html` iframe.
 */
export function attachTestPanelHost(iframeEl, options = {}) {
  const records = buildDemoCatalogRecords().map((r) => structuredClone(r));
  let selectedKey = options.initialTarget || 'local:primary';
  let emergencyLatched = Boolean(options.emergencyLatched);
  let emergencyEpoch = emergencyLatched ? 1 : 0;
  const capabilities = {
    emergencyStop: options.emergencyStopSupported !== false,
    lifecycle: options.lifecycleSupported !== false,
    windowRescue: options.windowRescueSupported !== false,
  };
  let epochCounter = 1;
  let seqCounter = 0;
  let activePort = null;

  if (options.initialTakeover === 'human') {
    const rec = records.find((r) => r.key === selectedKey);
    if (rec) rec.control = { ...rec.control, holder: 'human', kind: 'manual_lock', epoch: 9 };
  }

  function snapshotPayload() {
    return {
      ok: true,
      capabilities,
      snapshot: {
        runtime_instance: 'test-harness-host',
        rev: epochCounter,
        freshness: 'fresh',
        selected: selectedKey,
        emergency_latched: emergencyLatched,
        emergency_epoch: emergencyEpoch,
        records,
      },
    };
  }

  function pushFrame(port, targetKey, epoch) {
    const rec = records.find((r) => r.key === targetKey);
    if (!rec || !port) return;
    seqCounter += 1;
    const pngBytes = dataUrlToBytes(renderSyntheticPngDataUrl(rec, document));
    const pkt = encodeMediaFrameV2({
      kind: 'png',
      flags: MEDIA_FLAGS.FULL_FRAME | MEDIA_FLAGS.KEYFRAME,
      epoch,
      geometryRev: rec.geometry?.rev || 1,
      seq: seqCounter,
      baseSeq: 0,
      ptsUs: Date.now() * 1000,
    }, pngBytes);
    port.postMessage(pkt.buffer, [pkt.buffer]);
  }

  function simulateLost(targetKey, reason = 'SSH tunnel EOF · last frame frozen') {
    const rec = records.find((r) => r.key === targetKey);
    if (rec) {
      rec.presence = 'offline';
      rec.connection = { ...rec.connection, phase: 'lost', last_error: reason };
    }
    if (activePort) {
      activePort.postMessage(encodeControlMessage({
        type: 'lost',
        target: targetKey,
        epoch: epochCounter,
        reason,
        lastSeq: seqCounter,
      }));
    }
  }

  function onMessage(ev) {
    if (ev.source !== iframeEl.contentWindow) return;
    const msg = ev.data;
    if (!msg || msg.channel !== 'kiki.panel.v1' || msg.kind !== 'request') return;

    if (msg.method === 'plugin.call') {
      const { id, action, args: body = {} } = msg;
      let result = { ok: true };
      if (action === 'state') {
        result = snapshotPayload();
      } else if (action === 'select') {
        selectedKey = body.targetId || selectedKey;
        result = snapshotPayload();
      } else if (action === 'takeover') {
        const rec = records.find((r) => r.key === (body.targetId || selectedKey));
        if (rec) {
          const active = Boolean(body.active);
          rec.control = {
            ...rec.control,
            holder: active ? 'human' : 'free',
            kind: active ? 'manual_lock' : 'soft',
            epoch: (rec.control?.epoch || 0) + 1,
          };
          result = { ok: true, control: rec.control, snapshot: snapshotPayload().snapshot };
        }
      } else if (action === 'emergency_stop') {
        emergencyLatched = body.latched !== false;
        emergencyEpoch += 1;
        result = { ok: true, emergencyLatched, emergencyEpoch, snapshot: snapshotPayload().snapshot };
      } else if (action === 'lifecycle') {
        if (body.op === 'connect' && body.target === 'uu-device:7788990') {
          const recA = { ...records[1], label: 'Lab Render Node (RTX 4090)' };
          const recB = { ...records[0], label: 'Office Workstation (Existing)' };
          result = {
            ok: true,
            status: 'candidate',
            candidates: [
              { sessionId: 'win-4090', hwnd: '0x9A120', title: 'UU Remote — Lab Render Node (RTX 4090)', width: 2560, height: 1440, thumbnailDataUrl: renderSyntheticPngDataUrl(recA, document) },
              { sessionId: 'win-office', hwnd: '0x9B404', title: 'UU Remote — Office Workstation (Existing)', width: 1920, height: 1080, thumbnailDataUrl: renderSyntheticPngDataUrl(recB, document) },
            ],
          };
        } else if (body.op === 'reconnect') {
          const rec = records.find((r) => r.key === body.target);
          if (rec) {
            rec.presence = 'online';
            rec.connection = { ...rec.connection, phase: 'ready', last_error: null };
          }
          result = { ok: true, snapshot: snapshotPayload().snapshot };
        } else {
          result = { ok: true, snapshot: snapshotPayload().snapshot };
        }
      } else if (action === 'action') {
        result = { ok: true };
      }
      iframeEl.contentWindow.postMessage({ channel: 'kiki.panel.v1', kind: 'response', id, ok: true, result }, '*');
      return;
    }

    if (msg.method === 'plugin.openStream') {
      const { id, args: body = {} } = msg;
      const targetKey = body.targetId || selectedKey;
      const rec = records.find((r) => r.key === targetKey) || records[0];
      epochCounter += 1;
      const epoch = epochCounter;
      const channel = new MessageChannel();
      activePort = channel.port1;
      activePort.onmessage = (portEv) => {
        const raw = portEv.data;
        if (!raw) return;
        const ctrl = typeof raw === 'string' ? JSON.parse(raw) : raw;
        if (!ctrl || typeof ctrl !== 'object') return;
        if (ctrl.type === 'bind' || ctrl.type === 'selectTarget') {
          selectedKey = ctrl.target || ctrl.targetId || selectedKey;
          epochCounter += 1;
          const nextRec = records.find((r) => r.key === selectedKey) || rec;
          activePort.postMessage(encodeControlMessage({
            type: 'bound',
            targetId: nextRec.key,
            targetKey: nextRec.key,
            epoch: epochCounter,
            geometry: nextRec.geometry,
            control: nextRec.control,
          }));
          pushFrame(activePort, nextRec.key, epochCounter);
        } else if (ctrl.type === 'clientReady' || ctrl.type === 'nudgeFrame' || ctrl.type === 'requestKeyframe') {
          pushFrame(activePort, selectedKey, epochCounter);
        }
      };

      iframeEl.contentWindow.postMessage({
        channel: 'kiki.panel.v1',
        kind: 'response',
        id,
        ok: true,
        result: {
          protocol: 'dive.screen.v2',
          subscriptionId: `sub-${epoch}`,
          targetKey: rec.key,
          epoch,
          actualCodec: 'png',
          headerFormat: 'dive.screen.v2',
          geometry: rec.geometry,
          control: rec.control,
        },
      }, '*', [channel.port2]);

      setTimeout(() => {
        pushFrame(activePort, rec.key, epoch);
        if (options.simulateLostAfterMs) {
          setTimeout(() => simulateLost(rec.key), options.simulateLostAfterMs);
        }
      }, 40);
    }
  }

  window.addEventListener('message', onMessage);
  return {
    simulateLost,
    dispose() {
      window.removeEventListener('message', onMessage);
      try { activePort?.close(); } catch {}
    },
  };
}
