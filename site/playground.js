import { box, path, progress, text, tr } from './showcase/paint.js';
import { mosaic, poster } from './showcase/mosaic.js';
import { studio } from './showcase/studio.js';
import { browser } from './showcase/browser.js';
import { phone } from './showcase/phone.js';
import { remote } from './showcase/remote.js';

await poster.decode();
const scenes = { mosaic, desktop: studio, browser, phone, remote };
const root = document.querySelector('.playground-shell');
const get = name => root.querySelector(`[data-pg-${name}]`);
const tabs = [...root.querySelectorAll('[data-pg-scene]')];
const views = root.querySelectorAll('[data-pg-vision]');
const stage = root.querySelector('.pg-stage');
const display = stage.querySelector('.pg-scene').getContext('2d');
const ink = stage.querySelector('.pg-draw-canvas').getContext('2d');
const hud = stage.querySelector('.pg-hud-layer').getContext('2d');
const reduced = matchMedia('(prefers-reduced-motion: reduce)');
const height = 368;
let width, small, scene, elapsed, lastFrame, request, pointer;
let playing = !reduced.matches;
let human = false;
let model = false;
let visible = false;
let stepState;

function resize() {
  const rect = stage.getBoundingClientRect();
  small = rect.width < 730;
  width = small ? 374 : 1080;
  const ratio = window.devicePixelRatio;
  let saved;
  if (!get('clear').hidden) {
    saved = document.createElement('canvas');
    saved.width = ink.canvas.width;
    saved.height = ink.canvas.height;
    saved.getContext('2d').drawImage(ink.canvas, 0, 0);
  }
  for (const c of [display, ink, hud]) {
    c.canvas.width = Math.round(rect.width * ratio);
    c.canvas.height = Math.round(rect.height * ratio);
    c.setTransform(c.canvas.width / width, 0, 0, c.canvas.height / height, 0, 0);
    c.lineJoin = c.lineCap = 'round';
  }
  if (saved) ink.drawImage(saved, 0, 0, width, height);
}

function clearInk() {
  ink.clearRect(0, 0, width, height);
  get('clear').hidden = true;
  pointer = null;
}

function inkPoint(event) {
  const rect = ink.canvas.getBoundingClientRect();
  return [(event.clientX - rect.left) * width / rect.width, (event.clientY - rect.top) * height / rect.height];
}

ink.canvas.addEventListener('pointerdown', event => {
  if (!human || !event.isPrimary || event.button !== 0) return;
  ink.canvas.setPointerCapture(event.pointerId);
  pointer = inkPoint(event);
  get('clear').hidden = false;
  ink.beginPath();
  ink.arc(...pointer, 4, 0, Math.PI * 2);
  ink.fillStyle = '#ff6434';
  ink.fill();
  ink.beginPath();
  ink.arc(...pointer, 10, 0, Math.PI * 2);
  ink.lineWidth = 1.5;
  ink.strokeStyle = '#ff7c45c0';
  ink.stroke();
});
ink.canvas.addEventListener('pointermove', event => {
  if (!human || !pointer || !ink.canvas.hasPointerCapture(event.pointerId)) return;
  ink.beginPath();
  ink.moveTo(...pointer);
  pointer = inkPoint(event);
  ink.lineTo(...pointer);
  ink.strokeStyle = '#ff5b28';
  ink.lineWidth = small ? 3 : 4;
  ink.stroke();
});
ink.canvas.addEventListener('lostpointercapture', () => { pointer = null; });
get('clear').addEventListener('click', clearInk);

function overlay({ cursor, clicks, focus, key, yielding, magnify }, t) {
  magnify?.(hud);
  const color = yielding ? '#ffc47c' : '#ff7548';
  if (focus) {
    const [x, y, w, h, r] = focus;
    hud.save();
    hud.shadowBlur = 14;
    hud.shadowColor = color;
    box(hud, x - 3, y - 3, w + 6, h + 6, r + 3, null, color, 1.7);
    hud.restore();
  }
  const [cx, cy] = cursor(t);
  for (const time of clicks) {
    const p = progress(t, time, time + .48);
    if (!p || p === 1) continue;
    hud.save();
    hud.globalAlpha = 1 - p;
    hud.beginPath();
    hud.arc(...cursor(time), 6 + 29 * p, 0, Math.PI * 2);
    hud.strokeStyle = '#ff5626';
    hud.fillStyle = '#ff562640';
    hud.lineWidth = 2;
    hud.stroke(); hud.fill();
    hud.restore();
  }
  hud.save();
  // Sample history on the scene clock, so the comet is independent of refresh rate.
  let from = cursor(t - .31);
  let vx = 0, vy = 0;
  for (let i = 1; i <= 22; i++) {
    const s = i / 22;
    const [x, y] = cursor(t - .31 * (1 - s));
    vx = vx * .42 + (x - from[0]) * .57;
    vy = vy * .42 + (y - from[1]) * .57;
    const to = [from[0] + vx, from[1] + vy];
    hud.globalAlpha = s * .85;
    hud.beginPath(); hud.moveTo(...from); hud.lineTo(...to);
    hud.strokeStyle = '#ff5d24';
    hud.lineWidth = 5 * s;
    hud.stroke();
    from = to;
  }
  hud.restore();
  hud.save();
  hud.translate(cx, cy);
  const sincePress = t - (clicks.findLast(time => time <= t) ?? -1);
  const scale = (small ? .79 : 1) * (1 - .22 * Math.exp(-12 * sincePress) * Math.cos(30 * sincePress));
  hud.scale(scale, scale);
  hud.shadowColor = '#1c110c99';
  hud.shadowBlur = 6;
  hud.shadowOffsetY = 2;
  path(hud, 'M0 0L27 11 15 15 11 27Z', yielding ? '#9c7046' : '#ef411c', 'white', 2);
  hud.shadowColor = 'transparent';
  path(hud, 'M3 3L14 14 11 23Z', '#ff9063');
  hud.restore();
  hud.font = '500 12px "JetBrains Mono", monospace';
  const w = hud.measureText(key).width + 22;
  box(hud, (width - w) / 2, 339, w, 25, 7, '#13151bf5', '#575a63');
  text(hud, key, width / 2, 351, 12, '#ffb594', 500, 'center', 'mono');
}

function render() {
  display.clearRect(0, 0, width, height);
  const frame = scene.frame(display, elapsed, small);
  hud.clearRect(0, 0, width, height);
  if (!model && !human) overlay(frame, elapsed);
  const state = [frame.step, frame.complete, frame.yielding, playing, human].join(':');
  if (state === stepState) return;
  stepState = state;
  Array.from(get('steps').children).forEach((li, i) => {
    li.classList.toggle('is-done', i < frame.step || !!frame.complete);
    if (i === frame.step && !frame.complete) li.setAttribute('aria-current', 'step');
    else li.removeAttribute('aria-current');
  });
  root.classList.toggle('is-yielding', !!frame.yielding);
  get('status-badge').textContent = human ? tr('Human Control', '人工接管中', 'Вы управляете')
    : !playing ? tr('Paused', '已暂停', 'Пауза')
    : frame.yielding ? tr('AI stopped', 'AI 已停手', 'ИИ остановлен')
    : frame.complete ? tr('Done', '已完成', 'Готово') : tr('AI running', 'AI 执行中', 'ИИ работает');
}

function advance(now) {
  if (lastFrame != null) elapsed = (elapsed + (now - lastFrame) / 1000) % scene.duration;
  lastFrame = now;
  render();
  request = requestAnimationFrame(advance);
}

function syncPlayback() {
  cancelAnimationFrame(request);
  lastFrame = null;
  root.classList.toggle('is-human-takeover', human);
  root.classList.toggle('is-paused', !playing);
  get('takeover').setAttribute('aria-pressed', human);
  get('takeover-label').textContent = human ? tr('Hand Back', '交还 AI', 'Вернуть ИИ') : tr('Take Over', '人工接管', 'Перехватить');
  get('play').title = playing ? tr('Pause playback', '暂停播放', 'Приостановить') : tr('Play', '播放', 'Воспроизвести');
  get('play').setAttribute('aria-label', get('play').title);
  render();
  if (playing && !human && visible && !document.hidden) request = requestAnimationFrame(advance);
}

function takeover() {
  pointer = null;
  human = !human;
  syncPlayback();
}
get('hint').textContent = tr('Draw here. Your marks stay when you hand back.', '直接在画面上涂画，交还后笔迹会保留。', 'Рисуйте на экране. Штрихи сохранятся.');
get('takeover').addEventListener('click', takeover);
window.addEventListener('keydown', event => {
  if (!event.altKey || event.ctrlKey || event.metaKey || event.repeat || event.code !== 'KeyT') return;
  if (event.target.isContentEditable || event.target.matches('input,textarea,select')) return;
  event.preventDefault();
  takeover();
  if (!visible) root.scrollIntoView({ block: 'center' });
});
get('play').addEventListener('click', () => {
  playing = !playing;
  syncPlayback();
});
get('replay').addEventListener('click', () => {
  clearInk();
  elapsed = 0;
  human = false;
  playing = true;
  syncPlayback();
});

function select(tab) {
  scene = scenes[tab.dataset.pgScene];
  tabs.forEach(item => {
    item.setAttribute('aria-selected', item === tab);
    item.tabIndex = item === tab ? 0 : -1;
  });
  root.querySelector('[role=tabpanel]').setAttribute('aria-labelledby', tab.id);
  get('prompt').textContent = scene.prompt;
  get('steps').replaceChildren(...scene.steps.map(label => {
    const step = document.createElement('li');
    step.textContent = label;
    return step;
  }));
  stepState = null;
  elapsed = playing && !human ? 0 : scene.poster;
  clearInk();
  syncPlayback();
}

tabs.forEach((tab, i) => {
  tab.addEventListener('click', () => { if (scene !== scenes[tab.dataset.pgScene]) select(tab); });
  tab.addEventListener('keydown', event => {
    const next = { ArrowLeft: i - 1, ArrowRight: i + 1, Home: 0, End: tabs.length - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    const target = tabs[(next + tabs.length) % tabs.length];
    target.focus();
    target.click();
  });
});
views.forEach(button => button.addEventListener('click', () => {
  model = button.dataset.pgVision === 'model';
  root.classList.toggle('is-model-vision', model);
  views.forEach(b => b.setAttribute('aria-pressed', b === button));
  if (!reduced.matches) root.querySelector('.pg-scan').animate([
    { backgroundPosition: '0 -150%', opacity: 0 }, { opacity: 1, offset: .45 }, { backgroundPosition: '0 100%', opacity: 0 }
  ], { duration: 260, easing: 'ease-out' });
  render();
}));

resize();
select(tabs[0]);
new ResizeObserver(() => { resize(); render(); }).observe(stage);
new IntersectionObserver(([entry]) => {
  visible = entry.isIntersecting;
  syncPlayback();
}).observe(stage);
document.addEventListener('visibilitychange', syncPlayback);
reduced.addEventListener('change', () => {
  playing = !reduced.matches;
  syncPlayback();
});
document.fonts.ready.then(render);

// Quick Start copy controls share the home-page entry point.
document.querySelectorAll('[data-copy-target]').forEach(button => {
  const original = button.textContent;
  button.addEventListener('click', async () => {
    const code = document.getElementById(button.dataset.copyTarget);
    try {
      await navigator.clipboard.writeText(code.textContent.trim());
    } catch {
      const selection = window.getSelection();
      selection.selectAllChildren(code);
      if (!document.execCommand('copy')) return;
      selection.removeAllRanges();
    }
    button.textContent = tr('Copied', '已复制', 'Скопировано');
    button.classList.add('is-copied');
    setTimeout(() => {
      button.textContent = original;
      button.classList.remove('is-copied');
    }, 1600);
  });
});
