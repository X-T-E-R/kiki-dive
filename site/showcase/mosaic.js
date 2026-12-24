import { box, dot, ease, flight, gradient, handset, path, text, tick, tr, trafficLights } from './paint.js';

export const poster = new Image();
poster.src = new URL('./liftoff.svg', import.meta.url);

const launch = .78;
const approve = 2.69;
const verify = 3.93;
const deploy = [tr('Deploy', '发布', 'Выпустить'), tr('Approve on phone', '请在手机上确认', 'Подтвердите на телефоне'), tr('Deployed', '已上线', 'Опубликовано')];

function desktop(c, [x, y, w, h], state, small) {
  c.save();
  c.translate(x, y);
  box(c, 0, 0, w, h, 11, '#1d2129', '#555862');
  c.clip();
  const bar = small ? 22 : 28;
  c.drawImage(poster, 0, bar, w, h - bar);
  trafficLights(c, 15, bar / 2);
  text(c, tr('Desktop · 4K', '电脑桌面 · 4K', 'Рабочий стол · 4K'), w / 2, bar / 2, small ? 10 : 12, '#f5f6fa', 600, 'center');
  if (!small) text(c, '3840 × 2160', w - 15, bar / 2, 10, '#c0c4ce', 400, 'right', 'mono');
  const px = small ? 8 : 26, py = small ? 32 : 55;
  const pw = small ? 113 : 228, ph = small ? 105 : 222;
  c.translate(px, py);
  c.shadowColor = '#05060d66';
  c.shadowBlur = 20;
  c.shadowOffsetY = 5;
  box(c, 0, 0, pw, ph, small ? 9 : 15, '#fffdf7f7');
  c.shadowColor = 'transparent';
  const margin = small ? 8 : 18, buttonHeight = small ? 26 : 39;
  if (!small) {
    path(c, 'M18 17h14v6h-8v8h-6zM42 41H28v-6h8v-8h6z', '#13161b');
    box(c, 26, 25, 8, 8, 0, '#d94626');
  }
  text(c, 'Kiki Dive', small ? 8 : 53, small ? 16 : 29, small ? 11 : 15, '#222429', 700, 'left', 'display');
  text(c, tr('Release', '生产发布', 'Релиз'), margin, small ? 37 : 78, small ? 21 : 41, '#121416', 700, 'left', 'display');
  const checks = [tr('Build passed', '构建通过', 'Сборка готова'), tr('Tests passed', '测试通过', 'Тесты пройдены')];
  checks.slice(0, small ? 1 : 2).forEach((label, i) => {
    const cy = small ? 57 : 118 + 23 * i;
    tick(c, margin + 6, cy, small ? 5 : 7);
    text(c, label, margin + (small ? 16 : 22), cy, small ? 10 : 13, '#364440');
  });
  const by = ph - margin - buttonHeight;
  box(c, margin, by, pw - 2 * margin, buttonHeight, small ? 6 : 8, ['#cb391b', '#302f36', '#10764c'][state]);
  text(c, deploy[state], pw / 2, by + buttonHeight / 2, small ? 11 : 14, 'white', 600, 'center', 'body', pw - margin * 2 - 12);
  c.restore();
  return [x + px + pw / 2, y + py + by + buttonHeight / 2];
}

function security(c, state, t) {
  const ready = state === 2;
  const color = ready ? '#14784e' : '#cd4423';
  const bloom = ease(t, launch, launch + .32);
  text(c, 'Kiki ID', 90, 48, 15, '#1b1e25', 700, 'center', 'display');
  c.save();
  c.translate(90, 115);
  c.scale(.86 + bloom * .14, .86 + bloom * .14);
  dot(c, 0, 0, 49, ready ? '#def4e4' : '#ffead9');
  const shield = 'M0-38Q17-28 32-28C32 9 30 22 0 38C-30 22-32 9-32-28Q-16-28 0-38';
  c.shadowColor = ready ? '#09685377' : '#9e301d66';
  c.shadowBlur = 10;
  c.shadowOffsetY = 6;
  path(c, shield, gradient(c, -15, -30, 18, 37, ...(ready ? ['#50d79a', '#02774b'] : ['#ff9653', '#e72f0b'])));
  c.shadowColor = 'transparent';
  path(c, 'M0-38V38C-30 22-32 9-32-28Q-16-28 0-38', '#ffffff26');
  if (ready) path(c, 'M-13-1l9 10 17-19', null, 'white', 6);
  else {
    path(c, 'M-8-4v-5a8 8 0 1 1 16 0v5', null, 'white', 4);
    box(c, -13, -6, 26, 22, 5, '#fffaf0');
    dot(c, 0, 3, 3, color);
    box(c, -1.5, 4, 3, 6, 1, color);
  }
  c.restore();
  text(c, [tr('Authenticator', '验证器', 'Защита входа'), tr('Confirm release', '确认发布', 'Подтвердить?'), tr('Approved', '已确认', 'Подтверждено')][state], 90, 190, 17, '#17191c', 700, 'center', 'display', 145);
  text(c, state ? 'Kiki Dive' : tr('No requests', '暂无请求', 'Нет запросов'), 90, 215, 13, '#535763', 500, 'center');
  text(c, '2FA  ·  Android', 90, 238, 11, '#616572', 500, 'center', 'mono');
  box(c, 18, 268, 144, 40, 20, state ? color : '#efebe4');
  text(c, [tr('Waiting', '等待请求', 'Ожидание'), tr('Approve', '同意发布', 'Разрешить'), tr('Done', '完成', 'Готово')][state], 90, 288, 15, state ? 'white' : '#585961', 600, 'center');
}

// A miniature desk camera. Its monitor and the release window share a single source of truth.
function desk(c, [x, y, w, h], live, t) {
  c.save();
  c.translate(x, y);
  c.scale(w / 300, h / 186);
  box(c, 0, 0, 300, 186, 10, gradient(c, 70, 0, 280, 90, '#392a30', '#9b654c', '#352936', '#20202a'), '#57535a');
  c.clip();
  const lamp = c.createRadialGradient(30, 109, 4, 33, 109, 124);
  lamp.addColorStop(0, '#ffd18a');
  lamp.addColorStop(.52, '#ff874a6e');
  lamp.addColorStop(1, '#f38b4500');
  box(c, 0, 0, 180, 165, 0, lamp);
  for (let i = 0; i < 9; i++) box(c, 225 + i * 10, 0, 4, 143, 0, '#0b080f45');
  path(c, 'M0 134L300 131V186H0', gradient(c, 0, 154, 300, 141, '#e99851', '#975037', '#4a3031', '#241d24'));
  for (let i = 0; i < 10; i++) path(c, `M0 ${139 + i * 5}l300 -4`, null, '#241a2829', .8);
  path(c, 'M25 139L8 83 38 56', null, '#241d20', 5);
  dot(c, 8, 83, 5, '#17151a');
  path(c, 'M32 64q9-23 22-7l11 10-33 17Z', '#272332');
  path(c, 'M32 84l33-17q-1 15-33 17', '#fff7b9');
  box(c, 10, 137, 35, 4, 2, '#362527');
  path(c, 'M145 111h13l4 29 19 3H122l20-3z', '#17171e');
  box(c, 69, 31, 163, 98, 4, '#101116', '#807067');
  box(c, 73, 35, 155, 88, 1, '#102432');
  c.drawImage(poster, 73, 35, 155, 88);
  box(c, 76, 38, 149, 82, 2, live ? '#00281578' : '#07162088');
  if (live) tick(c, 150, 64, 16, '#0eaa73');
  else text(c, '•••', 150, 63, 24, '#fff2c9', 600, 'center');
  text(c, live ? tr('Live', '已上线', 'Запущено') : tr('Standby', '待发布', 'Ожидание'), 150, 99, 21, 'white', 700, 'center', 'display');
  dot(c, 224, 126, 1, live ? '#22ff88' : '#ff7232');
  path(c, 'M92 151l105-1 15 16-134 2z', '#1a181c', '#746055', 2);
  for (let i = 0; i < 4; i++) {
    for (let j = 0; j < 13; j++) box(c, 95 + j * (7.7 + i * .4) - i * 3, 152 + i * 3.75, 6.4, 2.5, .8, '#ac8f72');
  }
  box(c, 221, 151, 15, 12, 6, '#cab097');
  path(c, 'M250 111h32l-4 32h-24z', gradient(c, 250, 0, 280, 0, '#e4955a', '#65352b'));
  for (let i = -3; i <= 3; i++) {
    c.save(); c.translate(265, 112); c.rotate(i * .36);
    path(c, `M0 0q-16-29 2 ${-58 + Math.abs(i) * 9}Q18-20 0 0`, i % 2 ? '#315846' : '#192e28');
    c.restore();
  }
  for (let i = 0; i < 186; i += 3) box(c, 0, i, 300, 1, 0, '#04040612');
  box(c, 9, 8, 118, 21, 5, '#0a0b10c9');
  dot(c, 20, 18, 3 + Math.sin(t * 5) * .5, '#ff5742');
  text(c, tr('Desk camera', '工位摄像头', 'Камера стола'), 30, 18, 12, 'white', 500, 'left', 'mono');
  c.restore();
}

export const mosaic = {
  prompt: tr('Deploy to production, approve the request on my phone, then check the desk monitor.', '发布到生产环境，在我手机上通过二次验证，再看工位屏幕确认上线。', 'Запусти релиз, подтверди запрос на телефоне и проверь результат на мониторе.'),
  steps: tr(['Deploy', 'Approve', 'Check monitor'], ['电脑发布', '手机确认', '查看工位屏幕'], ['Выпуск', 'Проверка 2FA', 'Монитор']),
  duration: 6.1, poster: 2.32,
  frame(c, t, small) {
    const pc = small ? [12, 13, 216, 149] : [24, 22, 544, 306];
    const phone = small ? [245, 53, 116, 232] : [596, 15, 160, 320];
    const camera = small ? [12, 175, 216, 131] : [784, 22, 272, 170];
    const state = Number(t >= launch) + Number(t >= approve);
    const verified = t >= verify;
    const button = desktop(c, pc, state, small);
    handset(c, ...phone.slice(0, 3), ctx => security(ctx, state, t));
    desk(c, camera, state === 2, t);
    const x = camera[0], y = camera[1] + camera[3] + (small ? 6 : 14), w = camera[2];
    const color = state === 2 ? '#78e8b1' : '#ffbb7c';
    box(c, x, y, w, small ? 25 : 122, 9, state === 2 ? '#132c25' : '#1d2027', state === 2 ? '#306656' : '#363943');
    if (!small) {
      text(c, tr('Production', '生产环境', 'Продакшен'), x + 18, y + 24, 14, '#edeff3', 600);
      text(c, 'main', x + w - 18, y + 24, 12, '#bac0cd', 500, 'right', 'mono');
      const p = .3 + ease(t, 0, launch) * .18 + ease(t, launch, approve) * .23 + ease(t, approve, approve + .3) * .29;
      for (let i = 0; i < 40; i++) box(c, x + 18 + i * 6, y + 46, 4, 18, 1, i / 40 < p ? color : '#42454d');
    }
    const cy = y + (small ? 12.5 : 92);
    if (state === 2) tick(c, x + 20, cy, 8);
    else dot(c, x + 20, cy, 4.5, color);
    text(c, [tr('Ready to deploy', '准备发布', 'Всё готово'), tr('Waiting for 2FA', '等待手机二次验证', 'Ожидание 2FA'), tr('Release is live', '发布成功', 'Релиз запущен')][state], x + 37, cy, small ? 12 : 18, color, 700, 'left', 'display');
    const tap = [phone[0] + phone[2] * .75, phone[1] + phone[3] * .81];
    const end = [camera[0] + camera[2] * .65, camera[1] + camera[3] * .56];
    const cursor = flight([0, pc[0] + pc[2] * .64, pc[1] + pc[3] * .47], [launch, ...button, -14], [1.27, ...button],
      [2.51, ...tap, small ? 52 : 104], [3.21, ...tap], [verify, ...end, 15], [5.1, ...end], [6.1, end[0] + 14, end[1] + 8]);
    const step = Number(t >= 1.27) + Number(t >= 3.21);
    const screens = [pc, phone, camera];
    const [cx, cyCursor] = cursor(t);
    const onScreen = screens.findIndex(([left, top, width, height]) => cx >= left && cx < left + width && cyCursor >= top && cyCursor < top + height);
    const active = onScreen === -1 ? step : onScreen;
    const [ax, ay, aw, ah] = screens[active];
    const [width, height] = [[3840, 2160], [1080, 2400], [1920, 1080]][active];
    const coords = onScreen < 0 ? tr('Switching screens', '正在跨屏', 'Смена экрана') : `${Math.floor((cx - ax) * width / aw)}, ${Math.floor((cyCursor - ay) * height / ah)}`;
    return { cursor, step, clicks: [launch, approve], complete: verified, focus: [...screens[active], active === 1 ? 24 : 11],
      key: `${['4K', 'Android', 'CAM'][active]}  ↦  ${coords}` };
  }
};
