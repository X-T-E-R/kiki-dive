#!/usr/bin/env node
/**
 * Zero-dependency bundler that compiles the 7 orthogonal ES modules in `preview/`
 * plus `preview/preview-shell.mjs` and `preview/styles.css` into a self-contained
 * `panel.html` compatible with Kiki `<iframe sandbox="allow-scripts">` srcdoc loading.
 *
 * Usage:
 *   node scripts/build-panel.mjs         # build panel.html
 *   node scripts/build-panel.mjs --check # verify panel.html is in sync with preview/ sources
 */

import { readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const PREVIEW_DIR = path.join(ROOT, 'preview');
const OUT_FILE = path.join(ROOT, 'panel.html');

// Topological dependency order across the 7 orthogonal modules + shell composition root
const MODULE_ORDER = [
  'wire-v2.mjs',
  'frame-sink.mjs',
  'input-router.mjs',
  'screen-session.mjs',
  'target-picker.mjs',
  'control-badge.mjs',
  'transport.mjs',
  'preview-shell.mjs',
];

function stripModuleSyntax(source, filename) {
  let code = source.replace(/\r\n/g, '\n');
  // Strip local relative imports between preview/*.mjs modules (multiline or single-line)
  code = code.replace(/^import\s+[\s\S]*?from\s+['"]\.\/[^'"]+['"];\s*$/gm, '');
  // Convert `export const/let/var/function/async function/class` to local declarations
  code = code.replace(/^export\s+(?=(?:async\s+)?(?:function|class|const|let|var)\b)/gm, '');
  return `  // ── preview/${filename} ──────────────────────────────────────────────\n${code.trim()}\n`;
}

async function renderPanelHtml() {
  const css = (await readFile(path.join(PREVIEW_DIR, 'styles.css'), 'utf8')).replace(/\r\n/g, '\n').trim();
  const chunks = [];
  for (const mod of MODULE_ORDER) {
    const raw = await readFile(path.join(PREVIEW_DIR, mod), 'utf8');
    chunks.push(stripModuleSyntax(raw, mod));
  }

  return `<!doctype html>
<html lang="en" data-theme="light">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>Dive Preview</title>
<style>
/* GENERATED from preview/styles.css by scripts/build-panel.mjs — do not edit panel.html directly */
${css}
</style>
</head>
<body>
<div id="diveShell" class="shell">
  <header class="topbar">
    <div class="topbar-left">
      <button id="targetTrigger" type="button" class="target-trigger" aria-haspopup="dialog" aria-label="Select Dive target">
        <span id="statusDot" class="status-dot" data-tone="accent"></span>
        <span id="protoTag" class="proto-tag">--</span>
        <span id="targetName" class="target-name">Disconnected</span>
        <span class="chevron" aria-hidden="true">
          <svg width="12" height="12" viewBox="0 0 16 16" fill="none"><path d="M4.5 6.5L8 10l3.5-3.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>
        </span>
      </button>
      <span id="resMeta" class="res-meta">--</span>
      <button id="connToggleBtn" type="button" class="btn conn-toggle-btn" hidden>Disconnect</button>
    </div>

    <div class="topbar-right">
      <span id="controlBadge" class="control-badge" data-tone="neutral">Free</span>
      <button id="takeoverBtn" type="button" class="btn" title="Toggle Human Takeover">Takeover</button>
      <button id="estopBtn" type="button" class="btn danger" title="Emergency Stop — halts all automation immediately" hidden>E-Stop</button>
      <span class="divider" aria-hidden="true"></span>
      <button id="traceBtn" type="button" class="btn icon-only active" title="Toggle AI action trajectory overlay" aria-label="Toggle AI trajectory">
        <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><circle cx="4" cy="12" r="2"/><circle cx="12" cy="4" r="2"/><path d="M5.5 10.5l5-5" stroke-dasharray="2 2"/></svg>
      </button>
      <button id="gridBtn" type="button" class="btn icon-only" title="Toggle 0..1000 coordinate grid" aria-label="Toggle coordinate grid">
        <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5"><rect x="2" y="2" width="12" height="12" rx="1.5"/><path d="M6 2v12M10 2v12M2 6h12M2 10h12"/></svg>
      </button>
      <button id="liveBtn" type="button" class="btn active" title="Toggle live stream">
        <svg width="10" height="10" viewBox="0 0 16 16" fill="none"><circle cx="8" cy="8" r="4" fill="currentColor"/></svg>
        <span class="btn-label-hide-sm">Live</span>
      </button>
      <button id="refreshBtn" type="button" class="btn icon-only" title="Request fresh keyframe" aria-label="Refresh frame">
        <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M13.5 8a5.5 5.5 0 1 1-1.6-3.9"/><path d="M13.5 2.5v3.6H9.9"/></svg>
      </button>
    </div>
  </header>

  <section id="contextBar" class="context-bar" aria-label="Target capability controls" hidden></section>

  <main id="stage" class="stage">
    <div id="lostBanner" class="lost-banner" role="alert" hidden>
      <div class="lost-banner-text">
        <span id="lostBannerTitle" class="lost-banner-title">Target Disconnected</span>
        <span id="lostBannerSub" class="lost-banner-sub">--</span>
      </div>
      <button id="lostReconnectBtn" type="button" class="btn primary">Reconnect</button>
    </div>

    <div id="deviceFrame" class="device-frame" data-kind="desktop" style="width:640px;height:360px">
      <div id="screenSurface" class="screen-surface" tabindex="0" aria-label="Live target canvas">
        <canvas id="screenCanvas" width="1280" height="720"></canvas>
        <svg id="gridSvg" class="overlay-svg" viewBox="0 0 1000 1000" preserveAspectRatio="none" hidden></svg>
        <svg id="traceSvg" class="overlay-svg trace-svg" viewBox="0 0 1000 1000" preserveAspectRatio="none"></svg>
      </div>
    </div>
  </main>

  <aside id="pickerPopover" class="picker-popover" role="dialog" aria-label="Target catalog" hidden>
    <div class="picker-head">
      <input id="pickerSearch" type="search" class="picker-search" placeholder="Filter targets..." autocomplete="off" />
      <div class="picker-quick-add">
        <button id="addAndroidBtn" type="button" class="btn">+ Pair Android</button>
        <button id="addVncBtn" type="button" class="btn">+ VNC / PVE</button>
      </div>
    </div>
    <div id="pickerList" class="picker-list"></div>
  </aside>

  <div id="modalBackdrop" class="modal-backdrop" role="dialog" aria-modal="true" hidden>
    <div class="modal-card">
      <div class="modal-head">
        <h2 id="modalTitle" class="modal-title"></h2>
        <button id="modalCloseBtn" type="button" class="btn icon-only" aria-label="Close modal">
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><path d="M4 4l8 8M12 4l-8 8"/></svg>
        </button>
      </div>
      <div id="modalBody" class="modal-body"></div>
      <div id="modalFoot" class="modal-foot"></div>
    </div>
  </div>

  <footer class="statusbar">
    <span id="telemetryLine" class="telemetry-line">idle</span>
    <button id="coordReadout" type="button" class="coord-readout" title="Live native & normalized coordinates">--</button>
  </footer>
</div>

<script>
// GENERATED from preview/*.mjs by scripts/build-panel.mjs — do not edit panel.html directly
(() => {
'use strict';

${chunks.join('\n')}
  if (typeof document !== 'undefined' && !window.__KIKI_DIVE_DEFER_AUTO_MOUNT__) {
    const shellRoot = document.getElementById('diveShell');
    if (shellRoot) {
      window.__KIKI_DIVE_PREVIEW__ = mountDivePreviewShell(shellRoot);
    }
  }
})();
</script>
</body>
</html>
`;
}

const html = await renderPanelHtml();

if (process.argv.includes('--check')) {
  let existing = '';
  try {
    existing = await readFile(OUT_FILE, 'utf8');
  } catch {}
  if (existing !== html) {
    process.stderr.write('panel.html is out of sync with preview/* sources. Run: node scripts/build-panel.mjs\n');
    process.exit(1);
  }
} else {
  await writeFile(OUT_FILE, html, 'utf8');
}
