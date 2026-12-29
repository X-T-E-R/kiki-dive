import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { promisify } from 'node:util';
import { computeScaledDimensions } from './coordinates.mjs';
import {
  applyGridOverlayToPng,
  cropAndScaleRgba,
  decodePngToRgba,
  encodeRgbaPng,
  parsePngDimensions,
} from './png-utils.mjs';

const execFileAsync = promisify(execFile);

export function createUnixDriver({ platform = process.platform } = {}) {
  async function listMonitorsDarwin() {
    const jxa = `
      ObjC.import('AppKit');
      const screens = $.NSScreen.screens;
      const count = screens.count;
      const primaryFrame = count > 0 ? screens.objectAtIndex(0).frame : { origin: { x: 0, y: 0 }, size: { width: 1920, height: 1080 } };
      const primaryH = primaryFrame.size.height;
      const out = [];
      let minX = 0, minY = 0, maxX = 1920, maxY = 1080;
      for (let i = 0; i < count; i++) {
        const s = screens.objectAtIndex(i);
        const f = s.frame;
        const scale = s.backingScaleFactor;
        const x = Math.round(f.origin.x);
        const y = Math.round(primaryH - f.origin.y - f.size.height);
        const w = Math.round(f.size.width);
        const h = Math.round(f.size.height);
        if (i === 0 || x < minX) minX = x;
        if (i === 0 || y < minY) minY = y;
        if (i === 0 || x + w > maxX) maxX = x + w;
        if (i === 0 || y + h > maxY) maxY = y + h;
        out.push({
          index: i,
          id: 'local:monitor-' + i,
          deviceName: 'Display ' + (i + 1),
          primary: i === 0,
          bounds: { x, y, width: w, height: h },
          workArea: { x, y, width: w, height: h },
          dpiX: Math.round(96 * scale),
          dpiY: Math.round(96 * scale),
          scaleFactor: Number(scale),
        });
      }
      const mouse = $.NSEvent.mouseLocation;
      const cursor = { x: Math.round(mouse.x), y: Math.round(primaryH - mouse.y) };
      JSON.stringify({ monitors: out, virtualScreen: { x: minX, y: minY, width: maxX - minX, height: maxY - minY }, cursor, selfElevated: true });
    `;
    const { stdout } = await execFileAsync('osascript', ['-l', 'JavaScript', '-e', jxa], { timeout: 6_000 });
    return JSON.parse(stdout.trim());
  }

  async function listMonitorsLinux() {
    try {
      const { stdout } = await execFileAsync('xrandr', ['--query'], { timeout: 5_000 });
      const monitors = [];
      const lineRe = /^(\S+)\s+connected\s+(primary\s+)?(\d+)x(\d+)\+(-?\d+)\+(-?\d+)/gm;
      let match;
      let idx = 0;
      while ((match = lineRe.exec(stdout)) !== null) {
        const w = Number(match[3]);
        const h = Number(match[4]);
        const x = Number(match[5]);
        const y = Number(match[6]);
        monitors.push({
          index: idx,
          id: `local:monitor-${idx}`,
          deviceName: match[1],
          primary: Boolean(match[2]) || idx === 0,
          bounds: { x, y, width: w, height: h },
          workArea: { x, y, width: w, height: h },
          dpiX: 96,
          dpiY: 96,
          scaleFactor: 1,
        });
        idx += 1;
      }
      if (monitors.length > 0) {
        const minX = Math.min(...monitors.map((m) => m.bounds.x));
        const minY = Math.min(...monitors.map((m) => m.bounds.y));
        const maxX = Math.max(...monitors.map((m) => m.bounds.x + m.bounds.width));
        const maxY = Math.max(...monitors.map((m) => m.bounds.y + m.bounds.height));
        const cursor = await getCursorPos();
        return {
          monitors,
          virtualScreen: { x: minX, y: minY, width: maxX - minX, height: maxY - minY },
          cursor,
          selfElevated: true,
        };
      }
    } catch {}
    return {
      monitors: [{
        index: 0,
        id: 'local:monitor-0',
        deviceName: 'default',
        primary: true,
        bounds: { x: 0, y: 0, width: 1920, height: 1080 },
        workArea: { x: 0, y: 0, width: 1920, height: 1080 },
        dpiX: 96,
        dpiY: 96,
        scaleFactor: 1,
      }],
      virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
      cursor: { x: 0, y: 0 },
      selfElevated: true,
    };
  }

  async function getCursorPos() {
    if (platform === 'darwin') {
      const info = await listMonitorsDarwin();
      return info.cursor;
    }
    try {
      const { stdout } = await execFileAsync('xdotool', ['getmouselocation', '--shell'], { timeout: 3_000 });
      const mx = /^X=(-?\d+)/m.exec(stdout);
      const my = /^Y=(-?\d+)/m.exec(stdout);
      return { x: mx ? Number(mx[1]) : 0, y: my ? Number(my[1]) : 0 };
    } catch {
      return { x: 0, y: 0 };
    }
  }

  async function capture(params) {
    const {
      originX = 0,
      originY = 0,
      targetW = 1920,
      targetH = 1080,
      hasCrop = false,
      cropX = 0,
      cropY = 0,
      cropW = targetW,
      cropH = targetH,
      maxWidth = 1280,
      maxHeight = 900,
      overlay = 'none',
    } = params;

    const viewX = hasCrop ? cropX : 0;
    const viewY = hasCrop ? cropY : 0;
    const viewW = hasCrop ? cropW : targetW;
    const viewH = hasCrop ? cropH : targetH;
    const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-cap-'));
    const shotPath = path.join(tmpDir, 'shot.png');

    try {
      const capX = originX + viewX;
      const capY = originY + viewY;
      if (platform === 'darwin') {
        await execFileAsync('screencapture', ['-x', '-t', 'png', '-R', `${capX},${capY},${viewW},${viewH}`, shotPath], { timeout: 10_000 });
      } else {
        let captured = false;
        try {
          await execFileAsync('grim', ['-g', `${capX},${capY} ${viewW}x${viewH}`, shotPath], { timeout: 8_000 });
          captured = true;
        } catch {}
        if (!captured) {
          await execFileAsync('import', ['-window', 'root', '-crop', `${viewW}x${viewH}+${capX}+${capY}`, '+repage', shotPath], { timeout: 8_000 });
        }
      }

      let pngBuf = await readFile(shotPath);
      const rawDim = parsePngDimensions(pngBuf);
      const scaled = computeScaledDimensions(rawDim.width, rawDim.height, maxWidth, maxHeight);
      if (scaled.width !== rawDim.width || scaled.height !== rawDim.height) {
        const decoded = decodePngToRgba(pngBuf);
        const resizedRgba = cropAndScaleRgba(decoded.rgba, decoded.width, decoded.height, null, scaled.width, scaled.height);
        pngBuf = encodeRgbaPng(scaled.width, scaled.height, resizedRgba);
      }
      if (overlay === 'grid') {
        pngBuf = applyGridOverlayToPng(pngBuf);
      }
      const finalDim = parsePngDimensions(pngBuf);
      const cursor = await getCursorPos();
      return {
        imageBase64: pngBuf.toString('base64'),
        byteLength: pngBuf.length,
        imageSize: { width: finalDim.width, height: finalDim.height },
        logicalSize: { width: targetW, height: targetH },
        targetOrigin: { x: originX, y: originY },
        cropBounds: hasCrop ? { x: viewX, y: viewY, width: viewW, height: viewH } : null,
        cursor,
        foregroundWindow: null,
        accessibility: [],
      };
    } finally {
      await rm(tmpDir, { recursive: true, force: true }).catch(() => {});
    }
  }

  return {
    platform,
    isReady: () => true,
    warmup: async () => ({ ok: true }),
    listMonitors: () => (platform === 'darwin' ? listMonitorsDarwin() : listMonitorsLinux()),
    getCursorPos,
    async listWindows(query = '') {
      const q = String(query || '').trim().toLowerCase();
      if (platform === 'darwin') {
        const jxa = `
          const se = Application('System Events');
          const procs = se.applicationProcesses.whose({ backgroundOnly: false })();
          const wins = [];
          for (const p of procs) {
            const pName = p.name();
            const pId = p.unixId();
            for (const w of p.windows()) {
              try {
                const pos = w.position();
                const sz = w.size();
                wins.push({
                  hwnd: pName + ':' + (w.name() || '0'),
                  windowId: pName + ':' + (w.name() || '0'),
                  title: w.name() || pName,
                  processId: pId,
                  processName: pName,
                  bounds: { x: pos[0], y: pos[1], width: sz[0], height: sz[1] },
                  dpi: 96,
                  scaleFactor: 1,
                  isMinimized: false,
                  isMaximized: false,
                  isForeground: Boolean(p.frontmost()),
                  isElevated: false,
                });
              } catch {}
            }
          }
          JSON.stringify(wins);
        `;
        const { stdout } = await execFileAsync('osascript', ['-l', 'JavaScript', '-e', jxa], { timeout: 8_000 });
        const all = JSON.parse(stdout.trim());
        return { windows: q ? all.filter((w) => w.title.toLowerCase().includes(q) || w.processName.toLowerCase().includes(q)) : all };
      }
      const { stdout } = await execFileAsync('wmctrl', ['-lGxp'], { timeout: 5_000 }).catch(() => ({ stdout: '' }));
      const windows = stdout.split('\n').filter(Boolean).map((line) => {
        const parts = line.trim().split(/\s+/);
        const id = parts[0];
        const pid = Number(parts[2]) || 0;
        const x = Number(parts[3]) || 0;
        const y = Number(parts[4]) || 0;
        const width = Number(parts[5]) || 800;
        const height = Number(parts[6]) || 600;
        const processName = parts[7] || '';
        const title = parts.slice(9).join(' ');
        return {
          hwnd: id,
          windowId: id,
          title,
          processId: pid,
          processName,
          bounds: { x, y, width, height },
          dpi: 96,
          scaleFactor: 1,
          isMinimized: false,
          isMaximized: false,
          isForeground: false,
          isElevated: false,
        };
      });
      return { windows: q ? windows.filter((w) => w.title.toLowerCase().includes(q) || w.processName.toLowerCase().includes(q)) : windows };
    },
    dispose: async () => {},
  };
}
