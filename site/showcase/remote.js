import { box, dot, ease, flight, gradient, path, text, tick, tr, trafficLights } from './paint.js';
import { poster } from './mosaic.js';

const takeover = 3.14;
const human = tr('Remote user', '远程用户', 'Пользователь');

function workstation(c, [x, y, w, h], t, small) {
  const stopped = t >= takeover;
  const title = small ? 24 : 30;
  const left = small ? 22 : 62, top = small ? 35 : 57;
  const tw = small ? 249 : 414, th = small ? 113 : 179;
  c.save(); c.translate(x, y);
  box(c, 0, 0, w, h, 11, gradient(c, 0, 0, w * .18, h, '#0d4051', '#91d1ba', '#ffd28a'), '#54817c');
  c.clip();
  c.save(); c.scale(w / 620, h / 300);
  dot(c, 493, 103, 53, '#ffe7af');
  path(c, 'M0 190L137 72l95 73 111-45 74 47 54-26 62 26 45-19 43-31v210H0', '#588d86');
  path(c, 'M0 217l69-76 92 34 41-24 76 52 67-12 66-33 89 24 120-61v190H0', '#326e70');
  path(c, 'M0 168l173 69 91-4 31-15 84 17 125-16 116-51v137H0', '#184050');
  path(c, 'M0 236q235 9 620 0v70H0', '#3f7c83');
  for (let i = 1; i < 18; i++) box(c, 434 + Math.sin(i * 14) * 53, 236 + i * 4, 103 + Math.cos(i) * 34, 1.5, 1, '#ffdea655');
  for (let i = 0; i < 11; i++) {
    c.save(); c.translate(547 + i * 8, 290); c.scale(.7 + i % 4 * .25, .7 + i % 5 * .23);
    path(c, 'M0 0L-22-12 -11-13 -17-26 -8-26 -14-44 -6-43 0-74 7-44 16-44 10-26 20-26 12-13 24-12Z', '#112c36');
    c.restore();
  }
  c.restore();
  box(c, 0, 0, w, title, 0, '#101822d9');
  text(c, tr('Remote VM', '远程虚拟机', 'Удалённая ВМ') + '  ·  node-02', 15, title / 2, small ? 11 : 14, '#fff', 600);
  text(c, '1920 × 1080', w - 16, title / 2, small ? 10 : 12, '#d6dde2', 500, 'right', 'mono');
  c.save(); c.translate(left, top);
  c.shadowColor = '#09112280'; c.shadowBlur = 20; c.shadowOffsetY = 6;
  box(c, 0, 0, tw, th, 9, '#111820f7', '#ffffff55');
  c.shadowColor = 'transparent';
  trafficLights(c, 14, 15);
  text(c, 'node-02 — bash', tw / 2, 15, small ? 10 : 12, '#c2ccd8', 500, 'center', 'mono');
  const cmd = '$ systemctl status worker';
  const fs = small ? 11 : 15;
  text(c, cmd.slice(0, Math.floor(ease(t, .13, 1.4) * cmd.length)), 16, small ? 42 : 59, fs, '#f7f7ee', 500, 'left', 'mono');
  if (t > 1.42) text(c, '● worker.service · running', 16, small ? 63 : 87, fs, '#7be0a9', 500, 'left', 'mono');
  const action = tr('Restart worker', '重启服务', 'Перезапуск');
  const bw = small ? 112 : 172, bh = small ? 24 : 34;
  box(c, 15, th - bh - 10, bw, bh, 5, '#2e3742', '#65737e');
  text(c, action, 15 + bw / 2, th - bh / 2 - 10, small ? 11 : 14, '#f1f3f7', 600, 'center');
  c.restore();
  if (!small) {
    box(c, w / 2 - 104, h - 47, 208, 38, 12, '#f8ffff33', '#ffffff33');
    ['#f59d57', '#4a93bc', '#eff3f4', '#49ae83', '#171c23', '#d95334'].forEach((color, i) => {
      const dx = w / 2 - 83 + i * 33;
      box(c, dx - 12, h - 40, 24, 24, 6, color);
      if (i === 4) path(c, `M${dx - 7} ${h - 33}l5 5-5 5m7 0h7`, null, 'white');
      else box(c, dx - 6, h - 34, 12, 12, i * 1.4, null, i === 2 ? '#28333f' : '#fff9e8', 2);
    });
  }
  if (stopped) {
    const p = ease(t, takeover, takeover + .78);
    const cx = tw + left - p * (small ? 91 : 117), cy = top + th * (.45 + .27 * p);
    c.save(); c.translate(cx, cy);
    path(c, 'M0 0l2 24 6-7 5 10 5-3-6-10 9-1Z', '#fffdf0', '#10171a', 1.8);
    box(c, 14, 19, small ? 87 : 122, small ? 22 : 29, 7, '#fff4db');
    text(c, human, 14 + (small ? 43.5 : 61), small ? 30 : 33, small ? 11 : 14, '#252017', 600, 'center', 'body', small ? 78 : 110);
    c.restore();
  }
  c.restore();
  return [x + left + bw + 14, y + top + th - bh / 2 - 10];
}

function local(c, x, y, w, h, small) {
  c.save();
  box(c, x, y, w, h, 9, '#171b21', '#526171');
  c.clip(); c.drawImage(poster, x, y, w, h);
  box(c, x, y, w, h, 9, '#08162180');
  box(c, x, y, w, small ? 20 : 27, 0, '#141a24dd');
  text(c, tr('Local desktop', '本机桌面', 'Мой компьютер'), x + 11, y + (small ? 10 : 14), small ? 11 : 13, '#f5f4f2', 600);
  const cx = x + w / 2, cy = y + h * .53;
  tick(c, cx, cy, small ? 10 : 16, '#11744f');
  text(c, tr('0 stray clicks', '误点 0 次', '0 лишних кликов'), cx, y + h * .82, small ? 13 : 18, '#fff', 700, 'center', 'display', w - 10);
  c.restore();
}

export const remote = {
  prompt: tr('Check the remote worker. If someone moves the mouse there, stop immediately.', '检查远程服务。那边有人动鼠标就立刻停手，别点到我的电脑。', 'Проверь сервис на удалённой машине. Если там сдвинут мышь, сразу остановись.'),
  steps: tr(['Connect', 'Check worker', 'Yield to user'], ['连接主机', '检查服务', '让出控制'], ['Связь', 'Проверка', 'Остановка']),
  duration: 7.4, poster: 4.62,
  frame(c, t, small) {
    const stopped = t >= takeover;
    const screen = small ? [12, 12, 350, 166] : [34, 24, 611, 303];
    const [bx, by] = workstation(c, screen, t, small);
    const left = small ? 12 : 709, top = small ? 192 : 24;
    const w = small ? 350 : 336;
    const color = stopped ? '#ffb272' : '#86e2bc';
    const h = small ? 46 : 106;
    box(c, left, top, w, h, 10, stopped ? '#482b22' : '#1d2a29', stopped ? '#e47644' : '#386c5b');
    const tx = left + (small ? 14 : 19);
    text(c, stopped ? tr('Mouse moved · AI stopped', '远端鼠标移动 · AI 立即停手', 'Движение мыши · ИИ остановлен') : tr('Remote control', '正在远程控制', 'Удалённое управление'), tx, top + (small ? 13 : 29), small ? 13 : 19, '#fff', 700, 'left', 'display', w - 34);
    text(c, stopped ? 'human_takeover_active' : 'kiki.cua.provider.v1', tx, top + (small ? 32 : 58), small ? 12 : 16, color, 500, 'left', 'mono');
    const px = small ? left + 155 : tx, py = small ? 267 : top + 85;
    text(c, stopped ? tr('Input blocked', '输入已拦截', 'Ввод остановлен') : 'RFB · node-02', px, py, 12, color, 500, 'left', 'mono');
    if (small) {
      local(c, left, 249, 141, 81, true);
      text(c, tr('No local fallback', '不回退到本机', 'Без перехода на ПК'), px, 310, 13, '#dbe7e4', 600);
    } else local(c, left, 155, w, 172, false);
    const pipeY = small ? 287 : 142;
    const pipeX = small ? px : left;
    const pipeWidth = small ? 179 : w;
    box(c, pipeX, pipeY, pipeWidth, 2, 1, '#4b4d52');
    if (stopped) {
      const middle = pipeX + pipeWidth / 2;
      box(c, middle - 20, pipeY - 4, 40, 10, 1, '#16181b');
      for (let i = -1; i <= 1; i++) path(c, `M${middle + i * 9 - 3} ${pipeY + 5}l6-9`, null, color, 3);
    } else dot(c, pipeX + pipeWidth * ((t * 1.65) % 1), pipeY, 4, color);
    const approach = flight([0, bx + 35, by - 41], [.89, bx, by - 38], [2.31, bx + (small ? 63 : 143), by - 64], [3.49, bx - 19, by]);
    const cursor = time => approach(Math.min(time, takeover));
    return { cursor, clicks: [.89], yielding: stopped, focus: [...screen, 11], step: stopped ? 2 : t > .89 ? 1 : 0,
      key: stopped ? tr('Stopped · 0 local clicks', '已停手 · 本机 0 次点击', 'Стоп · 0 кликов на ПК') : 'RFB · node-02' };
  }
};
