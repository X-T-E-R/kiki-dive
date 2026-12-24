import { box, dot, ease, flight, handset, path, progress, text, tick, tr } from './paint.js';
import { poster } from './mosaic.js';

const focus = 2.32, deploy = 4.84;
const code = 'CANARY';
const labels = tr(['Build passed', 'Tests passed', 'Signed APK'], ['构建通过', '测试通过', 'APK 已签名'], ['Сборка готова', 'Тесты пройдены', 'APK подписан']);

function dashboard(c, t) {
  const sent = t >= deploy, editing = t >= focus && !sent;
  const chars = Math.floor(progress(t, focus + .23, 3.92) * code.length);
  const scroll = ease(t, .72, 1.61) * 159 + Math.sin(Math.PI * progress(t, 1.43, 1.97)) * 6;
  c.save();
  box(c, 5, 62, 170, 270, 0, '#f5f4ef');
  c.clip();
  c.translate(0, -scroll);
  box(c, 14, 71, 152, 86, 9, '#243346');
  c.save(); c.clip(); c.drawImage(poster, 14, 71, 152, 86); c.restore();
  text(c, 'Kiki Dive', 23, 105, 17, 'white', 700, 'left', 'display');
  text(c, 'Android', 23, 125, 11, 'white', 500);
  text(c, tr('Release checks', '发布检查', 'Проверки'), 16, 181, 14, '#17181b', 700, 'left', 'display');
  labels.forEach((label, i) => {
    const y = 209 + i * 26;
    tick(c, 23, y, 6.5);
    text(c, label, 36, y, 11.5, '#2a3833', 500);
  });
  text(c, tr('Rollout', '灰度发布', 'Раскатка'), 16, 303, 16, '#17181b', 700, 'left', 'display');
  text(c, '25%', 162, 303, 15, sent ? '#147353' : '#b03b22', 600, 'right');
  box(c, 16, 323, 147, 5, 3, '#d9d7ce');
  box(c, 16, 323, 37, 5, 3, sent ? '#147353' : '#e4532d');
  dot(c, 53, 325, 6, sent ? '#147353' : '#c73b17');
  text(c, tr('Release name', '发布名称', 'Название'), 16, 354, 11, '#575961');
  box(c, 16, 368, 148, 39, 8, 'white', editing ? '#dd4c23' : '#d4d2c8', 1.5);
  text(c, code.slice(0, chars) + (editing && t % .68 < .42 ? '|' : ''), 27, 388, 14, '#181b21', 500, 'left', 'mono');
  box(c, 16, 431, 148, 40, 20, sent ? '#137851' : chars === code.length ? '#cc3a18' : '#33333a');
  text(c, sent ? tr('Live · 25%', '已上线 · 25%', 'Запущено · 25%') : tr('Deploy', '开始发布', 'Выпустить'), 90, 451, 14, 'white', 600, 'center', 'body', 130);
  c.restore();
  text(c, tr('Releases', '发布中心', 'Релизы'), 17, 44, 16, '#16171b', 700, 'left', 'display');
  dot(c, 153, 43, 11, sent ? '#158458' : '#1e3444');
  if (sent) tick(c, 153, 43, 10);
  else text(c, 'K', 153, 43, 12, 'white', 700, 'center', 'display');
}

export const phone = {
  prompt: tr('On my Android phone, name the release CANARY and roll it out to 25% of users.', '在我的安卓手机上，把这次发布命名为 CANARY，先推给 25% 的用户。', 'На Android назови релиз CANARY и запусти его для 25 % пользователей.'),
  steps: tr(['Swipe', 'Enter name', 'Deploy', 'Verify'], ['上滑', '输入名称', '发布', '确认上线'], ['Прокрутка', 'Ввод', 'Запуск', 'Проверка']),
  duration: 7.12, poster: 4.18,
  frame(c, t, small) {
    const sent = t >= deploy;
    const x = small ? 18 : 458, y = 9, w = 162;
    const target = (px, py) => [x + px * w / 180, y + py * w / 180];
    const line = sent ? '#5ee1aa' : '#ff8359';
    const titleX = small ? 199 : 64;
    if (!small) {
      for (let i = 0; i < 4; i++) box(c, 352 - i * 44, 25 - i * 44, 374 + i * 88, 294 + i * 88, 147 + i * 44, null, '#ffffff0e');
      path(c, 'M58 120h29v22H58zM65 120v-12h15v12M69 112v3m6-3v3M72 142v20', null, line, 2.7);
      path(c, 'M72 231v16q0 26 25 26h310q24 0 24-24v-30q0-20 27-20', null, '#444b56', 3);
      c.save(); c.setLineDash([11, 91]); c.lineDashOffset = -t * 96;
      path(c, 'M72 231v16q0 26 25 26h310q24 0 24-24v-30q0-20 27-20', null, line, 3);
      c.restore();
    }
    text(c, 'Android · ADB', titleX, small ? 42 : 185, small ? 18 : 32, '#fff', 700, 'left', 'display');
    text(c, 'android-usb-01', titleX, small ? 69 : 217, small ? 13 : 16, '#d4d7df', 500, 'left', 'mono');
    handset(c, x, y, w, ctx => dashboard(ctx, t));
    const cursor = flight([0, ...target(112, 176)], [.71, ...target(115, 288)], [1.4, ...target(103, 113)], [1.68, ...target(103, 113)],
      [focus, ...target(131, 232)], [3.95, ...target(133, 232)], [4.72, ...target(125, 297)], [deploy, ...target(125, 297)], [5.62, ...target(142, 322)]);
    const step = t < 1.83 ? 0 : t < 4 ? 1 : t < deploy ? 2 : 3;
    function magnify(c) {
      // Magnify the same moving content, rather than replaying a second copy of the form.
      const mx = small ? 202 : 690, my = small ? 125 : 102, mw = small ? 150 : 332;
      const magnification = mw / 156;
      const sourceY = 111 + ease(t, .7, 1.65) * 118 + ease(t, 3.99, 4.58) * 63;
      const mh = 52 * magnification;
      const [, top] = target(0, sourceY - 26);
      box(c, x + 8, top, w - 16, 46.8, 10, null, line, 1.6);
      path(c, `M${x + w - 6} ${top + 5}L${mx} ${my + 3}M${x + w - 6} ${top + 42}L${mx} ${my + mh - 3}`, null, line + '88', 1);
      c.save();
      box(c, mx, my, mw, mh, 12, '#f4f2ec');
      c.clip();
      c.translate(mx, my); c.scale(magnification, magnification); c.translate(-12, 26 - sourceY);
      dashboard(c, t);
      c.restore();
      box(c, mx, my, mw, mh, 12, null, line, 1.6);
      const verb = [tr('Swipe up', '向上滑动', 'Вверх'), tr('Type CANARY', '输入 CANARY', 'Ввод CANARY'), tr('Tap Deploy', '点击发布', 'Нажатие'), tr('25% live', '已上线 25%', 'Запущено: 25%')][step];
      text(c, verb, mx + mw / 2, small ? 225 : 269, small ? 16 : 22, line, 700, 'center', 'display');
      if (small) text(c, '1080 × 2400', mx + mw / 2, 279, 12, '#c3c9d0', 500, 'center', 'mono');
    }
    return { cursor, magnify, step, complete: sent, clicks: [.71, focus, deploy], key: tr(['ADB · Swipe ↑', 'ADB · Type', 'ADB · Tap', 'ADB · Live'], ['ADB · 上滑 ↑', 'ADB · 输入', 'ADB · 点击', 'ADB · 已上线'], ['ADB · Вверх ↑', 'ADB · Ввод', 'ADB · Нажатие', 'ADB · Запущено'])[step] };
  }
};
