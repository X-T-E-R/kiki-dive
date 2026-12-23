/* Kiki Dive — Interactive Multi-Screen CUA Playground & Copy Helpers */
(function () {
  'use strict';

  var COPY = {
    en: {
      aiRunning: 'AI Running',
      humanControl: 'Human Control',
      modelVision: 'Model Vision · Clean Frame',
      reobserving: 'Re-observing updated screen…',
      takeOver: 'Take Over',
      handBack: 'Hand Back',
      humanBanner: 'Human Control active — draw or click directly on the screen, then Hand Back (Alt+T)',
      visionBanner: 'WDA_EXCLUDEFROMCAPTURE · Clean Vision Frame · 0 HUD pixels',
      clearInk: 'Clear ink',
      dockHintAi: 'Click any surface tab, toggle Model Vision, or press Alt+T to draw directly.',
      dockHintHuman: 'Your strokes stay on screen when you hand control back.',
      copied: 'Copied',
      copy: 'Copy',
      scenes: {
        desktop: {
          prompt: '"Sketch a minimalist rabbit on the 4K artboard with one continuous stroke."',
          badge: 'LocalDesktop · 3840×2160 · 200% DPI',
          steps: [
            'observe(3840×2160, exclude_hud=true)',
            'click(tool: "Brush", key: "B")',
            'stroke(42 pts, smooth_bezier=true)',
            'verify(canvas_delta > 0)'
          ],
          keys: ['observe · 4K', 'Key: B (Brush)', 'stroke · 42 pts', 'verified · 0 HUD leak']
        },
        browser: {
          prompt: '"Filter Q4 Pending invoices in my logged-in tab and export CSV."',
          badge: 'EgoBrowser · Signed-in Session',
          steps: [
            'ego.attach(tab: "Invoices · Signed In")',
            'click(input: "#invoice-filter")',
            'type("Q4 Pending") + key("Enter")',
            'click(button: "Export CSV")'
          ],
          keys: ['ego.attach · live', 'Click #filter', 'Type: Q4 Pending + ↵', 'Click: Export CSV']
        },
        phone: {
          prompt: '"Scroll the Android release dashboard and tap Deploy Build over ADB."',
          badge: 'AndroidPhone · adb · 1080×2400',
          steps: [
            'adb.screenshot(serial: "android-usb-01")',
            'adb.swipe(540,1820 → 540,680)',
            'adb.tap(button: "Deploy Build")',
            'verify(status == "Live")'
          ],
          keys: ['adb screenshot', 'swipe ↑ 1140px', 'tap(540, 1490)', 'build live ✓']
        },
        remote: {
          prompt: '"Run diagnostics on pve:node-02; abort cleanly if remote human takes over."',
          badge: 'RemoteDesktop · kiki.cua.provider.v1',
          steps: [
            'bus.lease("pve:node-02", 1920×1080)',
            'remote.click(terminal, "run check")',
            'guard: TargetError::HumanTakeover',
            'local_desktop: 0 stray clicks'
          ],
          keys: ['kiki.cua.provider.v1', 'remote click (node-02)', 'refusal: HumanTakeover', 'local PC untouched']
        }
      }
    },
    zh: {
      aiRunning: 'AI 执行中',
      humanControl: '人工接管中',
      modelVision: '模型视野 · 纯净无浮层',
      reobserving: '正在重新看屏并接续本轮…',
      takeOver: '人工接管',
      handBack: '交还 AI',
      humanBanner: '已切入人工控制 — 可直接在画布上涂画或点击，再按 Alt+T 交还 AI 续跑',
      visionBanner: 'WDA_EXCLUDEFROMCAPTURE · 模型纯净观测帧 · 0 浮层像素',
      clearInk: '清除笔迹',
      dockHintAi: '点击上方切换四大屏幕、对比模型视野，或直接按 Alt+T 亲手在画面上画一笔。',
      dockHintHuman: '交还控制权后，你留下的笔迹会保留在画布上，AI 将基于新画面继续执行。',
      copied: '已复制',
      copy: '复制',
      scenes: {
        desktop: {
          prompt: '“在 4K 画板上用连续点列 stroke 一笔画出极简小兔子。”',
          badge: 'LocalDesktop · 3840×2160 · 200% DPI',
          steps: [
            'observe(3840×2160, 排除浮层)',
            'click(画笔工具, 快捷键 "B")',
            'stroke(42 点连续贝塞尔曲线)',
            'verify(画布笔迹增量已确认)'
          ],
          keys: ['看屏 · 4K 纯净帧', '按键: B (画笔)', 'stroke · 42 连续点', '验收通过 · 无浮层污染']
        },
        browser: {
          prompt: '“在已登录的财务后台筛出 Q4 待结账单并导出 CSV。”',
          badge: 'EgoBrowser · 已登录态直连',
          steps: [
            'ego.attach(已登录标签页 · 免扫码)',
            'click(筛选框 "#invoice-filter")',
            'type("Q4 Pending") + Enter',
            'click(按钮 "Export CSV")'
          ],
          keys: ['直连已登录标签页', '点击筛选栏', '输入: Q4 Pending + ↵', '点击: Export CSV']
        },
        phone: {
          prompt: '“通过 ADB 上滑安卓真机发布台，点击触发 Deploy Build。”',
          badge: 'AndroidPhone · adb · 1080×2400',
          steps: [
            'adb.screenshot(真机直连读屏)',
            'adb.swipe(540,1820 → 540,680)',
            'adb.tap(按钮 "Deploy Build")',
            'verify(真机状态已变绿)'
          ],
          keys: ['adb 真机截屏', '上滑手势 ↑ 1140px', '触控点击 (540, 1490)', '发布状态已确认 ✓']
        },
        remote: {
          prompt: '“通过统一总线操作远端虚拟机，远端人工接管时立即结构化拒绝。”',
          badge: 'RemoteDesktop · kiki.cua.provider.v1',
          steps: [
            'bus.lease("pve:node-02", 1920×1080)',
            'remote.click(远端终端运行诊断)',
            '拦截: TargetError::HumanTakeover',
            '本机桌面: 0 次误点'
          ],
          keys: ['kiki.cua.provider.v1', '远端点击 (node-02)', '结构化拒绝: 人工接管', '绝不回退误点本机']
        }
      }
    }
  };

  // Smooth rabbit outline waypoints in SVG viewBox (960 x 468), centered on the Photoshop artboard (x: 205..615, y: 84..394)
  var RABBIT_POINTS = [
    [390, 224], [372, 198], [356, 152], [358, 120], [372, 114], [386, 134], [396, 174], [402, 202],
    [414, 196], [426, 152], [442, 116], [456, 120], [456, 152], [442, 194], [434, 218],
    [454, 232], [462, 256], [452, 278], [434, 290], [458, 306], [472, 334], [466, 358],
    [478, 352], [488, 360], [482, 372], [464, 372], [436, 376], [374, 376], [350, 366],
    [348, 340], [362, 312], [384, 294], [366, 278], [358, 256], [368, 234], [390, 224]
  ];

  function lerp(a, b, t) {
    return a + (b - a) * t;
  }

  function samplePolyline(pts, progress) {
    if (progress <= 0) return { x: pts[0][0], y: pts[0][1], d: 'M' + pts[0][0] + ' ' + pts[0][1] };
    var totalSegs = pts.length - 1;
    var scaled = Math.min(progress, 1) * totalSegs;
    var idx = Math.floor(scaled);
    var frac = scaled - idx;
    var d = 'M' + pts[0][0] + ' ' + pts[0][1];
    for (var i = 1; i <= idx && i < pts.length; i++) {
      d += ' L' + pts[i][0] + ' ' + pts[i][1];
    }
    var x = pts[pts.length - 1][0];
    var y = pts[pts.length - 1][1];
    if (idx < totalSegs) {
      x = lerp(pts[idx][0], pts[idx + 1][0], frac);
      y = lerp(pts[idx][1], pts[idx + 1][1], frac);
      d += ' L' + x.toFixed(1) + ' ' + y.toFixed(1);
    }
    return { x: x, y: y, d: d };
  }

  function svgEl(tag, attrs) {
    var el = document.createElementNS('http://www.w3.org/2000/svg', tag);
    for (var k in attrs) {
      el.setAttribute(k, attrs[k]);
    }
    return el;
  }

  function initCopyButtons(lang) {
    var dict = COPY[lang] || COPY.en;
    document.querySelectorAll('[data-copy-target]').forEach(function (btn) {
      btn.addEventListener('click', function () {
        var targetId = btn.getAttribute('data-copy-target');
        var codeEl = document.getElementById(targetId);
        if (!codeEl) return;
        var text = codeEl.textContent.trim();
        var done = function () {
          btn.textContent = dict.copied;
          btn.classList.add('is-copied');
          setTimeout(function () {
            btn.textContent = dict.copy;
            btn.classList.remove('is-copied');
          }, 1600);
        };
        if (navigator.clipboard && navigator.clipboard.writeText) {
          navigator.clipboard.writeText(text).then(done).catch(function () {
            fallbackCopy(text);
            done();
          });
        } else {
          fallbackCopy(text);
          done();
        }
      });
    });
  }

  function fallbackCopy(text) {
    var ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    try { document.execCommand('copy'); } catch (_) {}
    document.body.removeChild(ta);
  }

  function initPlayground(root) {
    var lang = root.getAttribute('data-lang') === 'zh' ? 'zh' : 'en';
    var dict = COPY[lang];

    var state = {
      scene: 'desktop',
      visionMode: 'hud', // 'hud' | 'model'
      humanTakeover: false,
      phase: 0, // 0..1 loop
      lastTs: 0,
      trail: [],
      humanStrokes: 0,
      reobserveFlash: 0
    };

    var tabs = root.querySelectorAll('[data-pg-scene]');
    var visionBtns = root.querySelectorAll('[data-pg-vision]');
    var takeoverBtn = root.querySelector('[data-pg-takeover]');
    var clearBtn = root.querySelector('[data-pg-clear]');
    var statusBadge = root.querySelector('[data-pg-status-badge]');
    var surfaceBadge = root.querySelector('[data-pg-surface-badge]');
    var fcPrompt = root.querySelector('[data-pg-prompt]');
    var fcSteps = root.querySelector('[data-pg-steps]');
    var keyBubble = root.querySelector('[data-pg-keystroke]');
    var dockHint = root.querySelector('[data-pg-dock-hint]');
    var sceneSvg = root.querySelector('.pg-scene-svg');
    var hudSvg = root.querySelector('.pg-hud-svg');
    var drawCanvas = root.querySelector('.pg-draw-canvas');
    var drawCtx = drawCanvas ? drawCanvas.getContext('2d') : null;

    // Scene dynamic SVG references
    var refs = {};

    function resizeCanvas() {
      if (!drawCanvas) return;
      var rect = drawCanvas.getBoundingClientRect();
      if (!rect.width || !rect.height) return;
      var dpr = Math.min(window.devicePixelRatio || 1, 2);
      var prev = null;
      if (state.humanStrokes > 0 && drawCanvas.width > 0 && drawCanvas.height > 0) {
        prev = document.createElement('canvas');
        prev.width = drawCanvas.width;
        prev.height = drawCanvas.height;
        prev.getContext('2d').drawImage(drawCanvas, 0, 0);
      }
      drawCanvas.width = Math.round(rect.width * dpr);
      drawCanvas.height = Math.round(rect.height * dpr);
      drawCtx.setTransform(dpr, 0, 0, dpr, 0, 0);
      if (prev) {
        drawCtx.drawImage(prev, 0, 0, rect.width, rect.height);
      }
    }

    function clearHumanInk() {
      if (!drawCanvas || !drawCtx) return;
      drawCtx.clearRect(0, 0, drawCanvas.width, drawCanvas.height);
      state.humanStrokes = 0;
      if (clearBtn) clearBtn.classList.remove('is-visible');
    }

    // Human interactive drawing on canvas when Alt+T Take Over is active
    var drawing = false;
    var lastPt = null;

    function pointerPos(ev) {
      var rect = drawCanvas.getBoundingClientRect();
      return { x: ev.clientX - rect.left, y: ev.clientY - rect.top };
    }

    if (drawCanvas && drawCtx) {
      drawCanvas.addEventListener('pointerdown', function (ev) {
        if (!state.humanTakeover) return;
        drawing = true;
        drawCanvas.setPointerCapture(ev.pointerId);
        lastPt = pointerPos(ev);
        // Crisp click dot + ring
        drawCtx.save();
        drawCtx.beginPath();
        drawCtx.arc(lastPt.x, lastPt.y, 4, 0, Math.PI * 2);
        drawCtx.fillStyle = '#D94626';
        drawCtx.fill();
        drawCtx.beginPath();
        drawCtx.arc(lastPt.x, lastPt.y, 11, 0, Math.PI * 2);
        drawCtx.strokeStyle = 'rgba(217, 70, 38, 0.45)';
        drawCtx.lineWidth = 1.5;
        drawCtx.stroke();
        drawCtx.restore();
        state.humanStrokes += 1;
        if (clearBtn) clearBtn.classList.add('is-visible');
      });

      drawCanvas.addEventListener('pointermove', function (ev) {
        if (!drawing || !state.humanTakeover) return;
        var pt = pointerPos(ev);
        drawCtx.save();
        drawCtx.beginPath();
        drawCtx.moveTo(lastPt.x, lastPt.y);
        drawCtx.lineTo(pt.x, pt.y);
        drawCtx.strokeStyle = '#FF6A45';
        drawCtx.lineWidth = 3.2;
        drawCtx.lineCap = 'round';
        drawCtx.lineJoin = 'round';
        drawCtx.stroke();
        drawCtx.restore();
        lastPt = pt;
      });

      var endDraw = function () {
        drawing = false;
        lastPt = null;
      };
      drawCanvas.addEventListener('pointerup', endDraw);
      drawCanvas.addEventListener('pointercancel', endDraw);
    }

    if (clearBtn) {
      clearBtn.textContent = dict.clearInk;
      clearBtn.addEventListener('click', clearHumanInk);
    }

    function buildSceneDom(sceneId) {
      refs = {};
      while (sceneSvg.firstChild) sceneSvg.removeChild(sceneSvg.firstChild);

      if (sceneId === 'desktop') {
        // Photoshop-like 4K Studio Window
        sceneSvg.appendChild(svgEl('rect', { x: 0, y: 0, width: 960, height: 468, fill: '#15171C' }));
        // Top app bar
        sceneSvg.appendChild(svgEl('rect', { x: 0, y: 0, width: 960, height: 38, fill: '#1E2128' }));
        sceneSvg.appendChild(svgEl('line', { x1: 0, y1: 38, x2: 960, y2: 38, stroke: '#2D313B', 'stroke-width': 1 }));
        // App title + menu items
        var menuItems = ['Studio 4K', 'File', 'Edit', 'Layer', 'Brush: Ink 3px', '200% DPI'];
        var mx = 22;
        menuItems.forEach(function (txt, idx) {
          var t = svgEl('text', {
            x: mx, y: 24,
            fill: idx === 0 ? '#FFFFFF' : idx === 4 ? '#FF9F85' : '#8D95A5',
            'font-family': idx === 5 ? 'JetBrains Mono, monospace' : 'Plus Jakarta Sans, sans-serif',
            'font-size': idx === 0 ? '12.5' : '11.5',
            'font-weight': idx === 0 ? '700' : '500'
          });
          t.textContent = txt;
          sceneSvg.appendChild(t);
          mx += idx === 0 ? 92 : idx === 4 ? 112 : 52;
        });

        // Left Tool Rail
        sceneSvg.appendChild(svgEl('rect', { x: 0, y: 38, width: 54, height: 430, fill: '#191C22' }));
        sceneSvg.appendChild(svgEl('line', { x1: 54, y1: 38, x2: 54, y2: 468, stroke: '#2A2E37', 'stroke-width': 1 }));
        var tools = [
          { y: 60, label: 'V', active: false },
          { y: 102, label: 'B', active: true },
          { y: 144, label: 'P', active: false },
          { y: 186, label: 'E', active: false },
          { y: 228, label: 'T', active: false }
        ];
        tools.forEach(function (tool) {
          var box = svgEl('rect', {
            x: 11, y: tool.y, width: 32, height: 32, rx: 7,
            fill: tool.active ? 'rgba(217,70,38,0.22)' : '#232730',
            stroke: tool.active ? '#D94626' : '#323744',
            'stroke-width': 1.2
          });
          sceneSvg.appendChild(box);
          if (tool.active) refs.brushTool = box;
          var tl = svgEl('text', {
            x: 27, y: tool.y + 20, 'text-anchor': 'middle',
            fill: tool.active ? '#FF9F85' : '#9AA1AE',
            'font-family': 'JetBrains Mono, monospace', 'font-size': '12', 'font-weight': '600'
          });
          tl.textContent = tool.label;
          sceneSvg.appendChild(tl);
        });

        // Subtle studio dot grid background
        for (var gx = 84; gx < 640; gx += 28) {
          for (var gy = 64; gy < 436; gy += 28) {
            sceneSvg.appendChild(svgEl('circle', { cx: gx, cy: gy, r: 0.9, fill: '#2B303A' }));
          }
        }

        // Artboard shadow & warm paper canvas
        sceneSvg.appendChild(svgEl('rect', { x: 184, y: 74, width: 452, height: 342, rx: 10, fill: 'rgba(0,0,0,0.42)' }));
        sceneSvg.appendChild(svgEl('rect', { x: 180, y: 70, width: 452, height: 342, rx: 10, fill: '#FAF8F2', stroke: '#3A3F4A', 'stroke-width': 1 }));

        // Artboard header ruler
        var artLabel = svgEl('text', {
          x: 196, y: 92, fill: '#8B857B',
          'font-family': 'JetBrains Mono, monospace', 'font-size': '10.5'
        });
        artLabel.textContent = 'artboard_01.psd  ·  3840 × 2160  ·  stroke primitive';
        sceneSvg.appendChild(artLabel);

        // Faint construction guides on paper
        sceneSvg.appendChild(svgEl('line', { x1: 406, y1: 106, x2: 406, y2: 392, stroke: '#EDE8DD', 'stroke-width': 1, 'stroke-dasharray': '4 4' }));
        sceneSvg.appendChild(svgEl('line', { x1: 210, y1: 260, x2: 602, y2: 260, stroke: '#EDE8DD', 'stroke-width': 1, 'stroke-dasharray': '4 4' }));

        // Live Rabbit stroke path (drawn progressively)
        refs.rabbitPath = svgEl('path', {
          d: '', fill: 'none', stroke: '#141311',
          'stroke-width': 3.6, 'stroke-linecap': 'round', 'stroke-linejoin': 'round'
        });
        sceneSvg.appendChild(refs.rabbitPath);

        // Rabbit cute eye & rosy cheek (appear near end of stroke)
        refs.rabbitEye = svgEl('circle', { cx: 386, cy: 250, r: 3.4, fill: '#141311', opacity: '0' });
        refs.rabbitCheek = svgEl('circle', { cx: 398, cy: 261, r: 5.5, fill: 'rgba(217, 70, 38, 0.28)', opacity: '0' });
        refs.rabbitNose = svgEl('circle', { cx: 365, cy: 258, r: 2.3, fill: '#D94626', opacity: '0' });
        sceneSvg.appendChild(refs.rabbitEye);
        sceneSvg.appendChild(refs.rabbitCheek);
        sceneSvg.appendChild(refs.rabbitNose);

        // Right Layer Inspector (above where floating assistant sits)
        sceneSvg.appendChild(svgEl('rect', { x: 664, y: 56, width: 274, height: 156, rx: 10, fill: '#1B1E25', stroke: '#2C303A', 'stroke-width': 1 }));
        var lHead = svgEl('text', { x: 680, y: 80, fill: '#A0A7B4', 'font-family': 'JetBrains Mono, monospace', 'font-size': '11' });
        lHead.textContent = 'LAYERS · STROKE ENGINE';
        sceneSvg.appendChild(lHead);
        var layers = [
          { y: 98, name: 'Vector Ink · Rabbit', active: true },
          { y: 132, name: 'Paper Base (#FAF8F2)', active: false },
          { y: 166, name: 'Guide Grid (Hidden)', active: false }
        ];
        layers.forEach(function (ly) {
          sceneSvg.appendChild(svgEl('rect', {
            x: 678, y: ly.y, width: 246, height: 26, rx: 6,
            fill: ly.active ? 'rgba(217,70,38,0.16)' : '#232730',
            stroke: ly.active ? 'rgba(217,70,38,0.5)' : 'transparent'
          }));
          var lt = svgEl('text', {
            x: 690, y: ly.y + 17, fill: ly.active ? '#FFFFFF' : '#9AA1AE',
            'font-family': 'Plus Jakarta Sans, sans-serif', 'font-size': '11.5'
          });
          lt.textContent = ly.name;
          sceneSvg.appendChild(lt);
        });
      } else if (sceneId === 'browser') {
        // Logged-in Ego Chromium Browser Scene
        sceneSvg.appendChild(svgEl('rect', { x: 0, y: 0, width: 960, height: 468, fill: '#14171D' }));
        // Browser window frame
        sceneSvg.appendChild(svgEl('rect', { x: 36, y: 24, width: 888, height: 416, rx: 12, fill: '#FFFFFF', stroke: '#323743', 'stroke-width': 1.2 }));
        // Tab bar
        sceneSvg.appendChild(svgEl('path', { d: 'M36 36 Q36 24 48 24 H912 Q924 24 924 36 V64 H36 Z', fill: '#F1EFE9' }));
        // Window dots
        [56, 72, 88].forEach(function (cx, idx) {
          sceneSvg.appendChild(svgEl('circle', { cx: cx, cy: 44, r: 4.5, fill: idx === 0 ? '#E26D5A' : idx === 1 ? '#E6B85C' : '#5EB87A' }));
        });
        // Active Tab
        sceneSvg.appendChild(svgEl('rect', { x: 112, y: 31, width: 224, height: 33, rx: 8, fill: '#FFFFFF' }));
        var tabTxt = svgEl('text', { x: 128, y: 52, fill: '#111214', 'font-family': 'Plus Jakarta Sans, sans-serif', 'font-size': '12', 'font-weight': '600' });
        tabTxt.textContent = 'Acme Finance · Invoices';
        sceneSvg.appendChild(tabTxt);
        // URL Bar row
        sceneSvg.appendChild(svgEl('rect', { x: 36, y: 64, width: 888, height: 44, fill: '#FAF9F5' }));
        sceneSvg.appendChild(svgEl('line', { x1: 36, y1: 108, x2: 924, y2: 108, stroke: '#E5E0D6' }));
        sceneSvg.appendChild(svgEl('rect', { x: 112, y: 73, width: 510, height: 26, rx: 13, fill: '#FFFFFF', stroke: '#DDD7CB' }));
        var urlTxt = svgEl('text', { x: 130, y: 90, fill: '#4A4E57', 'font-family': 'JetBrains Mono, monospace', 'font-size': '11.5' });
        urlTxt.textContent = 'https://ops.acme.internal/invoices';
        sceneSvg.appendChild(urlTxt);
        // Signed-in Live Session pill
        sceneSvg.appendChild(svgEl('rect', { x: 642, y: 73, width: 172, height: 26, rx: 13, fill: 'rgba(27,122,78,0.12)', stroke: 'rgba(27,122,78,0.35)' }));
        sceneSvg.appendChild(svgEl('circle', { cx: 658, cy: 86, r: 4, fill: '#1B7A4E' }));
        var authTxt = svgEl('text', { x: 670, y: 90, fill: '#16653E', 'font-family': 'JetBrains Mono, monospace', 'font-size': '11', 'font-weight': '500' });
        authTxt.textContent = 'Signed in · Ego Live';
        sceneSvg.appendChild(authTxt);

        // Page Header + Filter Bar + Export Button
        var pHead = svgEl('text', { x: 72, y: 146, fill: '#111214', 'font-family': 'Space Grotesk, sans-serif', 'font-size': '20', 'font-weight': '700' });
        pHead.textContent = 'Vendor Invoices';
        sceneSvg.appendChild(pHead);

        // Search input box
        refs.searchBox = svgEl('rect', { x: 72, y: 164, width: 320, height: 38, rx: 8, fill: '#FAF9F5', stroke: '#D4CEC2', 'stroke-width': 1.4 });
        sceneSvg.appendChild(refs.searchBox);
        refs.searchText = svgEl('text', { x: 88, y: 188, fill: '#111214', 'font-family': 'JetBrains Mono, monospace', 'font-size': '13' });
        refs.searchText.textContent = 'Filter status or quarter…';
        sceneSvg.appendChild(refs.searchText);

        // Export CSV CTA button
        refs.exportBtn = svgEl('rect', { x: 414, y: 164, width: 136, height: 38, rx: 8, fill: '#111214' });
        sceneSvg.appendChild(refs.exportBtn);
        var expTxt = svgEl('text', { x: 482, y: 188, 'text-anchor': 'middle', fill: '#FFFFFF', 'font-family': 'Plus Jakarta Sans, sans-serif', 'font-size': '12.5', 'font-weight': '600' });
        expTxt.textContent = 'Export CSV';
        sceneSvg.appendChild(expTxt);

        // Table header
        sceneSvg.appendChild(svgEl('rect', { x: 72, y: 222, width: 520, height: 32, rx: 6, fill: '#F2EFE9' }));
        var th = svgEl('text', { x: 88, y: 242, fill: '#555861', 'font-family': 'JetBrains Mono, monospace', 'font-size': '11' });
        th.textContent = 'INVOICE        VENDOR               QUARTER     AMOUNT       STATUS';
        sceneSvg.appendChild(th);

        // Table rows
        var rows = [
          { y: 262, line: 'INV-4821       Northwind Cloud      Q4 2026     $4,280.00    Pending', match: true },
          { y: 298, line: 'INV-4822       Helios Labs          Q4 2026     $1,940.00    Pending', match: true },
          { y: 334, line: 'INV-4799       Boreal Fiber         Q3 2026     $890.00      Paid', match: false },
          { y: 370, line: 'INV-4825       Kestrel Design       Q4 2026     $3,120.00    Pending', match: true }
        ];
        refs.browserRows = [];
        rows.forEach(function (r) {
          var bg = svgEl('rect', { x: 72, y: r.y, width: 520, height: 30, rx: 5, fill: '#FFFFFF', stroke: '#ECE7DD' });
          sceneSvg.appendChild(bg);
          var txt = svgEl('text', { x: 88, y: r.y + 19, fill: '#1F2228', 'font-family': 'JetBrains Mono, monospace', 'font-size': '11.2' });
          txt.textContent = r.line;
          sceneSvg.appendChild(txt);
          refs.browserRows.push({ bg: bg, txt: txt, match: r.match });
        });

        // Export Toast (hidden initially)
        refs.exportToast = svgEl('g', { opacity: '0' });
        refs.exportToast.appendChild(svgEl('rect', { x: 72, y: 404, width: 292, height: 26, rx: 6, fill: '#1B7A4E' }));
        var toastT = svgEl('text', { x: 86, y: 421, fill: '#FFFFFF', 'font-family': 'JetBrains Mono, monospace', 'font-size': '11' });
        toastT.textContent = '✓ Downloaded q4-pending-3rows.csv';
        refs.exportToast.appendChild(toastT);
        sceneSvg.appendChild(refs.exportToast);
      } else if (sceneId === 'phone') {
        // Android Phone ADB Scene
        sceneSvg.appendChild(svgEl('rect', { x: 0, y: 0, width: 960, height: 468, fill: '#13151A' }));
        // Left subtle ADB telemetry readout
        var teleLines = [
          'ADB BRIDGE · LIVE',
          'device:  android-usb-01',
          'model:   Android 15',
          'display: 1080 × 2400',
          'transport: USB direct',
          'actions: tap / swipe / text / key'
        ];
        teleLines.forEach(function (line, i) {
          var t = svgEl('text', {
            x: 56, y: 112 + i * 28,
            fill: i === 0 ? '#FF9F85' : '#8A92A0',
            'font-family': 'JetBrains Mono, monospace',
            'font-size': i === 0 ? '12' : '11.5',
            'font-weight': i === 0 ? '600' : '400'
          });
          t.textContent = line;
          sceneSvg.appendChild(t);
        });

        // Phone outer bezel
        sceneSvg.appendChild(svgEl('rect', { x: 356, y: 24, width: 248, height: 420, rx: 34, fill: '#22262E', stroke: '#454C5B', 'stroke-width': 2 }));
        // Inner screen clip
        var defs = svgEl('defs', {});
        var cp = svgEl('clipPath', { id: 'phone-screen-clip' });
        cp.appendChild(svgEl('rect', { x: 368, y: 36, width: 224, height: 396, rx: 24 }));
        defs.appendChild(cp);
        sceneSvg.appendChild(defs);

        // Phone screen bg
        sceneSvg.appendChild(svgEl('rect', { x: 368, y: 36, width: 224, height: 396, rx: 24, fill: '#FAF9F5' }));
        // Status notch
        sceneSvg.appendChild(svgEl('rect', { x: 444, y: 44, width: 72, height: 14, rx: 7, fill: '#141518' }));

        // Scrollable content group inside phone
        var contentWrap = svgEl('g', { 'clip-path': 'url(#phone-screen-clip)' });
        refs.phoneScroll = svgEl('g', { transform: 'translate(0, 0)' });

        var pTitle = svgEl('text', { x: 386, y: 88, fill: '#111214', 'font-family': 'Space Grotesk, sans-serif', 'font-size': '16', 'font-weight': '700' });
        pTitle.textContent = 'Release Console';
        refs.phoneScroll.appendChild(pTitle);

        var cards = [
          { y: 106, title: 'Build #412 · main', meta: 'Checks passed · 2m ago', status: 'Ready' },
          { y: 184, title: 'Android Companion', meta: 'APK signed · 14.2 MB', status: 'Ready' },
          { y: 262, title: 'Canary Rollout', meta: 'Target: 25% devices', status: 'Pending' },
          { y: 340, title: 'Production Deploy', meta: 'v0.6.0-rc3 verified', status: 'Action' }
        ];
        cards.forEach(function (c) {
          refs.phoneScroll.appendChild(svgEl('rect', { x: 384, y: c.y, width: 192, height: 66, rx: 12, fill: '#FFFFFF', stroke: '#E2DDD2' }));
          var ct = svgEl('text', { x: 398, y: c.y + 25, fill: '#111214', 'font-family': 'Plus Jakarta Sans, sans-serif', 'font-size': '12.5', 'font-weight': '600' });
          ct.textContent = c.title;
          refs.phoneScroll.appendChild(ct);
          var cm = svgEl('text', { x: 398, y: c.y + 44, fill: '#6C7078', 'font-family': 'JetBrains Mono, monospace', 'font-size': '10' });
          cm.textContent = c.meta;
          refs.phoneScroll.appendChild(cm);
        });

        // Deploy button inside scrolled section
        refs.phoneDeployBtn = svgEl('rect', { x: 384, y: 422, width: 192, height: 42, rx: 10, fill: '#111214' });
        refs.phoneScroll.appendChild(refs.phoneDeployBtn);
        refs.phoneDeployTxt = svgEl('text', { x: 480, y: 447, 'text-anchor': 'middle', fill: '#FFFFFF', 'font-family': 'Plus Jakarta Sans, sans-serif', 'font-size': '13', 'font-weight': '600' });
        refs.phoneDeployTxt.textContent = 'Deploy Build';
        refs.phoneScroll.appendChild(refs.phoneDeployTxt);

        contentWrap.appendChild(refs.phoneScroll);
        sceneSvg.appendChild(contentWrap);
      } else if (sceneId === 'remote') {
        // Remote & VM Provider Bus Scene
        sceneSvg.appendChild(svgEl('rect', { x: 0, y: 0, width: 960, height: 468, fill: '#121419' }));

        // Left: Local Host (Untouched)
        sceneSvg.appendChild(svgEl('rect', { x: 42, y: 66, width: 264, height: 298, rx: 12, fill: '#1B1E26', stroke: '#2F3542', 'stroke-width': 1.2 }));
        var lh = svgEl('text', { x: 60, y: 96, fill: '#E5E7EB', 'font-family': 'Space Grotesk, sans-serif', 'font-size': '14', 'font-weight': '700' });
        lh.textContent = 'Local Host · Windows 11';
        sceneSvg.appendChild(lh);
        var ls = svgEl('text', { x: 60, y: 116, fill: '#8C93A2', 'font-family': 'JetBrains Mono, monospace', 'font-size': '10.5' });
        ls.textContent = 'local:primary · isolated';
        sceneSvg.appendChild(ls);

        // Local safe shield box
        sceneSvg.appendChild(svgEl('rect', { x: 60, y: 142, width: 228, height: 84, rx: 9, fill: 'rgba(27,122,78,0.12)', stroke: 'rgba(45,212,134,0.32)' }));
        var safe1 = svgEl('text', { x: 76, y: 174, fill: '#6EE7B7', 'font-family': 'JetBrains Mono, monospace', 'font-size': '12', 'font-weight': '600' });
        safe1.textContent = '0 STRAY CLICKS';
        sceneSvg.appendChild(safe1);
        var safe2 = svgEl('text', { x: 76, y: 198, fill: '#A7F3D0', 'font-family': 'Plus Jakarta Sans, sans-serif', 'font-size': '11.5' });
        safe2.textContent = 'Never falls back to local PC';
        sceneSvg.appendChild(safe2);

        // Bus Protocol Bridge
        sceneSvg.appendChild(svgEl('line', { x1: 306, y1: 204, x2: 438, y2: 204, stroke: '#3B4252', 'stroke-width': 2, 'stroke-dasharray': '6 5' }));
        refs.busPulse = svgEl('circle', { cx: 340, cy: 204, r: 5, fill: '#D94626' });
        sceneSvg.appendChild(refs.busPulse);
        sceneSvg.appendChild(svgEl('rect', { x: 318, y: 164, width: 108, height: 24, rx: 6, fill: '#222630', stroke: '#383F4E' }));
        var busTxt = svgEl('text', { x: 372, y: 180, 'text-anchor': 'middle', fill: '#CBD2DF', 'font-family': 'JetBrains Mono, monospace', 'font-size': '9.5' });
        busTxt.textContent = 'provider.v1';
        sceneSvg.appendChild(busTxt);

        // Right: Remote VM / UU Remote Node
        refs.remoteFrame = svgEl('rect', { x: 438, y: 52, width: 476, height: 326, rx: 12, fill: '#191C24', stroke: '#3E4656', 'stroke-width': 1.4 });
        sceneSvg.appendChild(refs.remoteFrame);
        sceneSvg.appendChild(svgEl('rect', { x: 438, y: 52, width: 476, height: 36, rx: 12, fill: '#232732' }));
        var rh = svgEl('text', { x: 458, y: 75, fill: '#FFFFFF', 'font-family': 'JetBrains Mono, monospace', 'font-size': '11.5', 'font-weight': '500' });
        rh.textContent = 'pve:node-02 (1920×1080) · Remote VM';
        sceneSvg.appendChild(rh);

        // Remote terminal window inside VM
        sceneSvg.appendChild(svgEl('rect', { x: 462, y: 108, width: 428, height: 170, rx: 8, fill: '#0D0F13', stroke: '#2C313C' }));
        var termLines = [
          '$ kikidive targets select pve:node-02',
          'active_target: pve:node-02 [OnlineControllable]',
          '$ systemctl status worker-ingest',
          '● worker-ingest.service — active (running)'
        ];
        termLines.forEach(function (tl, idx) {
          var t = svgEl('text', {
            x: 478, y: 136 + idx * 28,
            fill: idx === 3 ? '#6EE7B7' : idx === 0 || idx === 2 ? '#FF9F85' : '#A9B1C0',
            'font-family': 'JetBrains Mono, monospace', 'font-size': '11.5'
          });
          t.textContent = tl;
          sceneSvg.appendChild(t);
        });

        // Structured refusal banner (flashes during guard phase)
        refs.refusalBanner = svgEl('g', { opacity: '0' });
        refs.refusalBanner.appendChild(svgEl('rect', { x: 462, y: 294, width: 428, height: 58, rx: 8, fill: 'rgba(217,70,38,0.16)', stroke: '#D94626', 'stroke-width': 1.3 }));
        var rf1 = svgEl('text', { x: 478, y: 318, fill: '#FFB29E', 'font-family': 'JetBrains Mono, monospace', 'font-size': '11.5', 'font-weight': '600' });
        rf1.textContent = 'TargetError::HumanTakeover { target_id: "pve:node-02" }';
        var rf2 = svgEl('text', { x: 478, y: 338, fill: '#E5E7EB', 'font-family': 'Plus Jakarta Sans, sans-serif', 'font-size': '11.5' });
        rf2.textContent = 'Structured refusal returned — local host remains completely untouched.';
        refs.refusalBanner.appendChild(rf1);
        refs.refusalBanner.appendChild(rf2);
        sceneSvg.appendChild(refs.refusalBanner);
      }
    }

    // Build reusable HUD SVG elements (trail + click ripple + vermilion dart cursor)
    var hudTrailPath = svgEl('path', {
      d: '', fill: 'none', stroke: '#FF6A45',
      'stroke-width': 3, 'stroke-linecap': 'round', 'stroke-linejoin': 'round', opacity: '0.68'
    });
    var hudRipple = svgEl('circle', {
      cx: 0, cy: 0, r: 0, fill: 'rgba(217, 70, 38, 0.22)', stroke: '#FF7E5F', 'stroke-width': 1.8, opacity: '0'
    });
    var hudDartGroup = svgEl('g', { transform: 'translate(390, 224)' });
    // Signature Kiki Dive Dart Cursor (crisp angled arrowhead + vermilion core)
    hudDartGroup.appendChild(svgEl('path', {
      d: 'M0 0 L22 10 L13 13 L10 22 Z',
      fill: '#D94626', stroke: '#FFFFFF', 'stroke-width': 1.8, 'stroke-linejoin': 'round'
    }));
    hudSvg.appendChild(hudTrailPath);
    hudSvg.appendChild(hudRipple);
    hudSvg.appendChild(hudDartGroup);

    function syncChrome() {
      var sc = dict.scenes[state.scene];
      if (surfaceBadge) surfaceBadge.textContent = sc.badge;
      if (fcPrompt) fcPrompt.textContent = sc.prompt;

      tabs.forEach(function (t) {
        var active = t.getAttribute('data-pg-scene') === state.scene;
        t.classList.toggle('is-active', active);
        t.setAttribute('aria-selected', active ? 'true' : 'false');
      });

      visionBtns.forEach(function (b) {
        var active = b.getAttribute('data-pg-vision') === state.visionMode;
        b.classList.toggle('is-active', active);
        b.setAttribute('aria-pressed', active ? 'true' : 'false');
      });

      root.classList.toggle('is-model-vision', state.visionMode === 'model');
      root.classList.toggle('is-human-takeover', state.humanTakeover);

      if (takeoverBtn) {
        takeoverBtn.classList.toggle('is-active', state.humanTakeover);
        var labelSpan = takeoverBtn.querySelector('[data-pg-takeover-label]');
        if (labelSpan) {
          labelSpan.textContent = state.humanTakeover ? dict.handBack : dict.takeOver;
        }
      }

      if (statusBadge) {
        statusBadge.classList.remove('is-live', 'is-human', 'is-vision');
        var dot = '<span class="pg-live-dot"></span>';
        if (state.humanTakeover) {
          statusBadge.classList.add('is-human');
          statusBadge.innerHTML = dot + dict.humanControl;
        } else if (state.reobserveFlash > 0) {
          statusBadge.classList.add('is-live');
          statusBadge.innerHTML = dot + dict.reobserving;
        } else if (state.visionMode === 'model') {
          statusBadge.classList.add('is-vision');
          statusBadge.innerHTML = dot + dict.modelVision;
        } else {
          statusBadge.classList.add('is-live');
          statusBadge.innerHTML = dot + dict.aiRunning;
        }
      }

      if (dockHint) {
        dockHint.textContent = state.humanTakeover ? dict.dockHintHuman : dict.dockHintAi;
      }

      renderSteps(0);
    }

    function renderSteps(stepIdx) {
      if (!fcSteps) return;
      var sc = dict.scenes[state.scene];
      var html = '';
      sc.steps.forEach(function (s, idx) {
        var cls = idx < stepIdx ? 'is-done' : idx === stepIdx ? 'is-current' : '';
        html += '<div class="pg-fc-step ' + cls + '"><span class="pg-fc-step-mark"></span><span>' + s + '</span></div>';
      });
      fcSteps.innerHTML = html;
      if (keyBubble) {
        keyBubble.textContent = sc.keys[Math.min(stepIdx, sc.keys.length - 1)];
      }
    }

    function updateFrame(phase) {
      var cursorX = 390;
      var cursorY = 224;
      var rippleAlpha = 0;
      var rippleR = 0;
      var stepIdx = 0;

      if (state.scene === 'desktop') {
        if (phase < 0.14) {
          // Move to Brush tool & click
          var t0 = phase / 0.14;
          cursorX = lerp(260, 27, t0);
          cursorY = lerp(210, 118, t0);
          if (t0 > 0.72) {
            rippleAlpha = 1 - (t0 - 0.72) / 0.28;
            rippleR = 6 + (t0 - 0.72) * 56;
          }
          if (refs.rabbitPath) refs.rabbitPath.setAttribute('d', '');
          if (refs.rabbitEye) refs.rabbitEye.setAttribute('opacity', '0');
          if (refs.rabbitCheek) refs.rabbitCheek.setAttribute('opacity', '0');
          if (refs.rabbitNose) refs.rabbitNose.setAttribute('opacity', '0');
          stepIdx = t0 < 0.45 ? 0 : 1;
        } else if (phase < 0.22) {
          // Glide from Brush tool to start of rabbit stroke
          var t1 = (phase - 0.14) / 0.08;
          cursorX = lerp(27, RABBIT_POINTS[0][0], t1);
          cursorY = lerp(118, RABBIT_POINTS[0][1], t1);
          stepIdx = 1;
        } else if (phase < 0.84) {
          // Draw continuous rabbit stroke!
          var t2 = (phase - 0.22) / 0.62;
          var sample = samplePolyline(RABBIT_POINTS, t2);
          cursorX = sample.x;
          cursorY = sample.y;
          if (refs.rabbitPath) refs.rabbitPath.setAttribute('d', sample.d);
          if (t2 > 0.85) {
            var eOp = ((t2 - 0.85) / 0.15).toFixed(2);
            if (refs.rabbitEye) refs.rabbitEye.setAttribute('opacity', eOp);
            if (refs.rabbitCheek) refs.rabbitCheek.setAttribute('opacity', eOp);
            if (refs.rabbitNose) refs.rabbitNose.setAttribute('opacity', eOp);
          }
          stepIdx = 2;
        } else {
          // Hold completed rabbit & verify
          var full = samplePolyline(RABBIT_POINTS, 1);
          if (refs.rabbitPath) refs.rabbitPath.setAttribute('d', full.d);
          if (refs.rabbitEye) refs.rabbitEye.setAttribute('opacity', '1');
          if (refs.rabbitCheek) refs.rabbitCheek.setAttribute('opacity', '1');
          if (refs.rabbitNose) refs.rabbitNose.setAttribute('opacity', '1');
          cursorX = lerp(full.x, 515, (phase - 0.84) / 0.16);
          cursorY = lerp(full.y, 170, (phase - 0.84) / 0.16);
          stepIdx = 3;
        }
      } else if (state.scene === 'browser') {
        var typed = 'Q4 Pending';
        if (phase < 0.22) {
          var b0 = phase / 0.22;
          cursorX = lerp(620, 195, b0);
          cursorY = lerp(125, 183, b0);
          if (b0 > 0.72) {
            rippleAlpha = 1 - (b0 - 0.72) / 0.28;
            rippleR = 6 + (b0 - 0.72) * 52;
          }
          if (refs.searchText) refs.searchText.textContent = 'Filter status or quarter…';
          if (refs.searchBox) refs.searchBox.setAttribute('stroke', b0 > 0.7 ? '#D94626' : '#D4CEC2');
          if (refs.exportToast) refs.exportToast.setAttribute('opacity', '0');
          if (refs.browserRows) refs.browserRows.forEach(function (r) { r.bg.setAttribute('opacity', '1'); r.txt.setAttribute('opacity', '1'); });
          stepIdx = b0 < 0.5 ? 0 : 1;
        } else if (phase < 0.58) {
          var b1 = (phase - 0.22) / 0.36;
          var chars = Math.max(1, Math.round(b1 * typed.length));
          cursorX = 195 + chars * 7;
          cursorY = 183;
          if (refs.searchBox) refs.searchBox.setAttribute('stroke', '#D94626');
          if (refs.searchText) refs.searchText.textContent = typed.slice(0, chars) + (b1 < 0.92 ? '|' : '');
          if (b1 > 0.85 && refs.browserRows) {
            refs.browserRows.forEach(function (r) {
              var op = r.match ? '1' : '0.25';
              r.bg.setAttribute('opacity', op);
              r.txt.setAttribute('opacity', op);
            });
          }
          stepIdx = 2;
        } else if (phase < 0.78) {
          var b2 = (phase - 0.58) / 0.20;
          cursorX = lerp(265, 482, b2);
          cursorY = 183;
          if (refs.searchText) refs.searchText.textContent = typed;
          if (b2 > 0.75) {
            rippleAlpha = 1 - (b2 - 0.75) / 0.25;
            rippleR = 6 + (b2 - 0.75) * 60;
            if (refs.exportBtn) refs.exportBtn.setAttribute('fill', '#D94626');
          }
          stepIdx = 3;
        } else {
          cursorX = 482;
          cursorY = 183;
          if (refs.searchText) refs.searchText.textContent = typed;
          if (refs.exportBtn) refs.exportBtn.setAttribute('fill', '#1B7A4E');
          if (refs.exportToast) refs.exportToast.setAttribute('opacity', '1');
          stepIdx = 3;
        }
      } else if (state.scene === 'phone') {
        if (phase < 0.2) {
          var p0 = phase / 0.2;
          cursorX = lerp(420, 480, p0);
          cursorY = lerp(280, 360, p0);
          if (refs.phoneScroll) refs.phoneScroll.setAttribute('transform', 'translate(0, 0)');
          if (refs.phoneDeployBtn) refs.phoneDeployBtn.setAttribute('fill', '#111214');
          if (refs.phoneDeployTxt) refs.phoneDeployTxt.textContent = 'Deploy Build';
          stepIdx = 0;
        } else if (phase < 0.55) {
          var p1 = (phase - 0.2) / 0.35;
          cursorX = 480;
          cursorY = lerp(360, 175, p1);
          var scrollY = -92 * p1;
          if (refs.phoneScroll) refs.phoneScroll.setAttribute('transform', 'translate(0, ' + scrollY.toFixed(1) + ')');
          rippleAlpha = 0.45;
          rippleR = 12;
          stepIdx = 1;
        } else if (phase < 0.78) {
          var p2 = (phase - 0.55) / 0.23;
          if (refs.phoneScroll) refs.phoneScroll.setAttribute('transform', 'translate(0, -92)');
          cursorX = 480;
          cursorY = lerp(175, 350, p2);
          if (p2 > 0.72) {
            rippleAlpha = 1 - (p2 - 0.72) / 0.28;
            rippleR = 8 + (p2 - 0.72) * 56;
            if (refs.phoneDeployBtn) refs.phoneDeployBtn.setAttribute('fill', '#D94626');
          }
          stepIdx = 2;
        } else {
          if (refs.phoneScroll) refs.phoneScroll.setAttribute('transform', 'translate(0, -92)');
          cursorX = 480;
          cursorY = 350;
          if (refs.phoneDeployBtn) refs.phoneDeployBtn.setAttribute('fill', '#1B7A4E');
          if (refs.phoneDeployTxt) refs.phoneDeployTxt.textContent = 'Deployed ✓';
          stepIdx = 3;
        }
      } else if (state.scene === 'remote') {
        if (refs.busPulse) {
          var bx = 310 + ((phase * 3) % 1) * 124;
          refs.busPulse.setAttribute('cx', bx.toFixed(1));
        }
        if (phase < 0.52) {
          var r0 = phase / 0.52;
          cursorX = lerp(520, 742, r0);
          cursorY = lerp(155, 224, Math.sin(r0 * Math.PI));
          if (r0 > 0.45 && r0 < 0.62) {
            rippleAlpha = 1 - Math.abs(r0 - 0.53) / 0.09;
            rippleR = 14;
          }
          if (refs.refusalBanner) refs.refusalBanner.setAttribute('opacity', '0');
          if (refs.remoteFrame) refs.remoteFrame.setAttribute('stroke', '#3E4656');
          stepIdx = r0 < 0.4 ? 0 : 1;
        } else {
          cursorX = 742;
          cursorY = 224;
          if (refs.refusalBanner) refs.refusalBanner.setAttribute('opacity', '1');
          if (refs.remoteFrame) refs.remoteFrame.setAttribute('stroke', '#D94626');
          stepIdx = phase < 0.78 ? 2 : 3;
        }
      }

      // Update trail
      state.trail.push([cursorX, cursorY]);
      if (state.trail.length > 18) state.trail.shift();
      if (state.trail.length > 1) {
        var td = 'M' + state.trail[0][0].toFixed(1) + ' ' + state.trail[0][1].toFixed(1);
        for (var i = 1; i < state.trail.length; i++) {
          td += ' L' + state.trail[i][0].toFixed(1) + ' ' + state.trail[i][1].toFixed(1);
        }
        hudTrailPath.setAttribute('d', td);
      }

      hudDartGroup.setAttribute('transform', 'translate(' + cursorX.toFixed(1) + ',' + cursorY.toFixed(1) + ')');
      hudRipple.setAttribute('cx', cursorX.toFixed(1));
      hudRipple.setAttribute('cy', cursorY.toFixed(1));
      hudRipple.setAttribute('r', rippleR.toFixed(1));
      hudRipple.setAttribute('opacity', rippleAlpha.toFixed(2));

      renderSteps(stepIdx);
    }

    function toggleTakeover() {
      state.humanTakeover = !state.humanTakeover;
      if (!state.humanTakeover) {
        // Handed back to AI: brief re-observe flash
        state.reobserveFlash = 1.4;
      }
      syncChrome();
    }

    tabs.forEach(function (tab) {
      tab.addEventListener('click', function () {
        var next = tab.getAttribute('data-pg-scene');
        if (!next || next === state.scene) return;
        state.scene = next;
        state.phase = next === 'desktop' ? 0.56 : 0.18;
        state.trail = [];
        buildSceneDom(next);
        syncChrome();
        updateFrame(state.phase);
      });
    });

    visionBtns.forEach(function (btn) {
      btn.addEventListener('click', function () {
        var next = btn.getAttribute('data-pg-vision');
        if (!next) return;
        state.visionMode = next;
        syncChrome();
      });
    });

    if (takeoverBtn) {
      takeoverBtn.addEventListener('click', toggleTakeover);
    }

    // Real Alt+T keyboard shortcut support!
    window.addEventListener('keydown', function (ev) {
      if (ev.altKey && (ev.key === 't' || ev.key === 'T')) {
        var tag = document.activeElement && document.activeElement.tagName;
        if (tag === 'INPUT' || tag === 'TEXTAREA') return;
        ev.preventDefault();
        toggleTakeover();
      }
    });

    window.addEventListener('resize', resizeCanvas);

    // Initialize
    var humanBanner = root.querySelector('.pg-human-banner');
    var visionBanner = root.querySelector('.pg-vision-banner');
    if (humanBanner) humanBanner.textContent = dict.humanBanner;
    if (visionBanner) visionBanner.textContent = dict.visionBanner;

    buildSceneDom(state.scene);
    syncChrome();
    resizeCanvas();
    updateFrame(0.42); // Start mid-stroke so first paint immediately shows the live rabbit + dart!

    var prefersReduced = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    if (!prefersReduced) {
      state.phase = 0.42;
      var tick = function (ts) {
        if (!state.lastTs) state.lastTs = ts;
        var dt = Math.min((ts - state.lastTs) / 1000, 0.1);
        state.lastTs = ts;

        if (state.reobserveFlash > 0) {
          state.reobserveFlash = Math.max(0, state.reobserveFlash - dt);
          if (state.reobserveFlash === 0) syncChrome();
        }

        if (!state.humanTakeover) {
          state.phase = (state.phase + dt / 7.5) % 1;
          updateFrame(state.phase);
        }
        window.requestAnimationFrame(tick);
      };
      window.requestAnimationFrame(tick);
    }
  }

  document.addEventListener('DOMContentLoaded', function () {
    var htmlLang = (document.documentElement.lang || 'en').toLowerCase().indexOf('zh') === 0 ? 'zh' : 'en';
    initCopyButtons(htmlLang);
    var pg = document.querySelector('.playground-shell');
    if (pg) initPlayground(pg);
  });
})();
