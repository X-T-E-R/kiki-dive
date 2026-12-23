import { box, dot, ease, flight, gradient, path, progress, text, tick, tr, trafficLights } from './paint.js';

const invoices = [
  ['4821', 'Northwind Cloud', 4280, true],
  ['4822', 'Helios Labs', 1940, true],
  ['4823', 'Boreal Fiber', 890, false],
  ['4824', 'Atlas Storage', 1050, false],
  ['4825', 'Kestrel Design', 3120, true]
];
const pending = tr('Unpaid', '待付款', 'Не оплачено');
const all = tr('All invoices', '全部账单', 'Все счета');
const paid = tr('Paid', '已付款', 'Оплачено');
const money = new Intl.NumberFormat(document.documentElement.lang, { style: 'currency', currency: 'USD', maximumFractionDigits: 0 });
const open = 1.35, filter = 2.54, exportAt = 4.88, done = 6.15;

function chart(c, x, y, w, h, rows, t) {
  const from = [11, 20, 14, 13, 21, 25, 17, 38, 30, 28, 40, 49, 30, 56, 58, 50, 66];
  const to = [11, 17, 8, 12, 19, 22, 12, 29, 15, 14, 21, 26, 29, 50, 30, 36, 45];
  const mix = ease(t, filter, filter + .5);
  const reveal = progress(t, 0, .86);
  c.save(); c.translate(x, y);
  for (let i = 1; i <= 3; i++) box(c, 0, h * i / 3, w, 1, 0, '#ffffff23');
  const visible = (rows.length === invoices.length ? reveal : 1) * (from.length - 1);
  c.beginPath();
  for (let i = 0; i <= visible; i++) c.lineTo(i * w / (from.length - 1), h - (from[i] + (to[i] - from[i]) * mix) / 76 * h);
  c.strokeStyle = '#ff9466'; c.lineWidth = 2.8; c.stroke();
  c.lineTo(reveal * w, h); c.lineTo(0, h);
  c.fillStyle = gradient(c, 0, 0, 0, h, '#ff713fab', '#ff713f00'); c.fill();
  if (reveal === 1) dot(c, w, h - (66 - mix * 21) / 76 * h, 4, '#ff9565');
  c.restore();
}

function summary(c, rows, t, small) {
  const x = small ? 14 : 65, y = small ? 49 : 64;
  c.save(); c.translate(x, y);
  box(c, 0, 0, small ? 346 : 265, small ? 65 : 247, 10, gradient(c, 0, 0, 245, 245, '#313842', '#191b20'));
  text(c, tr('Q4 · Cloud billing', '第四季度 · 云账单', 'Облако · IV квартал'), small ? 13 : 19, small ? 16 : 27, small ? 11 : 15, '#efefe9', 600);
  text(c, money.format(rows.reduce((sum, r) => sum + r[2], 0)), small ? 13 : 19, small ? 42 : 71, small ? 26 : 37, 'white', 700, 'left', 'display', small ? 138 : 230);
  if (small) chart(c, 180, 8, 149, 48, rows, t);
  else {
    chart(c, 21, 97, 220, 103, rows, t);
    tr(['Oct', 'Nov', 'Dec'], ['10 月', '11 月', '12 月'], ['Окт', 'Ноя', 'Дек']).forEach((month, i) => text(c, month, 23 + 95 * i, 222, 12, '#d8dbe0'));
  }
  c.restore();
}

export const browser = {
  prompt: tr('Use the browser I’m signed into. Export my unpaid Q4 invoices as a CSV.', '直接用我已经登录的浏览器，把第四季度没付的账单导出成 CSV。', 'Открой мою вкладку без повторного входа и выгрузи неоплаченные счета за IV квартал в CSV.'),
  steps: tr(['Use open tab', 'Filter', 'Check rows', 'Export CSV'], ['直连标签页', '筛选', '核对', '导出 CSV'], ['Вкладка', 'Фильтр', 'Проверка', 'Экспорт']),
  duration: 8.1, poster: 6.6,
  frame(c, t, small) {
    const filtered = t >= filter, saved = t >= done;
    const rows = invoices.filter(row => !filtered || row[3]);
    const left = small ? 8 : 44, right = small ? 366 : 1036;
    const x = small ? 15 : 359, y = small ? 121 : 64;
    const end = right - (small ? 7 : 26), w = end - x;
    const fw = small ? 106 : 151, fh = small ? 28 : 34;
    const ex = end - (small ? 72 : 124), fx = ex - fw - 9;
    box(c, left, 9, right - left, 324, 13, '#fffefd');
    box(c, left, 9, right - left, 34, [13, 13, 0, 0], '#e6e6e6');
    trafficLights(c, left + 16, 26);
    if (!small) {
      box(c, left + 69, 15, 176, 28, [8, 8, 0, 0], '#fffefd');
      text(c, tr('Orbit · Invoices', 'Orbit · 账单', 'Orbit · Счета'), left + 83, 29, 12, '#20252e', 600);
      path(c, 'M267 25l7 7m0-7-7 7', null, '#767a80');
      box(c, 315, 15, 455, 22, 11, '#f5f5f5');
    }
    text(c, small ? 'orbit.example' : 'orbit.example/billing/invoices', small ? 68 : 335, 26, small ? 10 : 11, '#4c5058', 500, 'left', 'mono');
    tick(c, right - (small ? 116 : 171), 26, 7);
    text(c, tr('Signed in', '已登录', 'Вход выполнен'), right - (small ? 101 : 154), 26, small ? 10 : 13, '#126244', 600, 'left', 'body', small ? 65 : 105);
    dot(c, right - 21, 26, 11, '#344353');
    text(c, 'K', right - 21, 26, 12, 'white', 700, 'center', 'display');
    summary(c, rows, t, small);
    text(c, tr('Invoices', '账单', 'Счета'), x + 4, y + fh / 2, small ? 16 : 24, '#15171c', 700, 'left', 'display');
    box(c, fx, y, fw, fh, 7, '#fff', t >= open && !filtered ? '#dd512d' : '#c9cdd2');
    text(c, filtered ? pending : all, fx + 10, y + fh / 2, small ? 11 : 13, '#171920', 600, 'left', 'body', fw - 34);
    path(c, `M${fx + fw - 20} ${y + fh / 2 - 2}l4 4 4-4`, null, '#44484f');
    box(c, ex, y, end - ex, fh, 7, saved ? '#15764e' : '#17191e');
    text(c, saved ? tr('Saved', '已导出', 'Готово') : small ? '↓ CSV' : tr('Export CSV', '导出 CSV', 'Экспорт CSV'), (ex + end) / 2, y + fh / 2, small ? 11 : 13, 'white', 600, 'center');
    const ty = y + fh + (small ? 6 : 18), rowHeight = small ? 29 : 36;
    const columns = [x + 7, x + w * .23, x + w * .70, x + w * .85];
    box(c, x, ty, w, 25, 5, '#f0f0ec');
    tr(['ID', 'Vendor', 'Amount', 'Status'], ['编号', '供应商', '金额', '状态'], ['№', 'Поставщик', 'Сумма', 'Статус']).forEach((v, i) => {
      text(c, v, columns[i], ty + 12, small ? 10 : 12, '#535764', 600, ['left', 'left', 'right', 'center'][i]);
    });
    rows.forEach(([id, vendor, amount, unpaid], i) => {
      const cy = ty + 25 + rowHeight * (i + .5);
      const swept = t > filter + .34 && t < exportAt && Math.floor((t - filter - .34) / .43) === i;
      box(c, x, cy + rowHeight / 2 - 1, w, 1, 0, '#e8e8e7');
      if (swept) box(c, x, cy - rowHeight / 2, w, rowHeight, 4, '#ffe9d6');
      const fs = small ? 10.5 : 13;
      text(c, '#' + id, columns[0], cy, fs, '#545967', 500, 'left', 'mono');
      text(c, vendor, columns[1], cy, fs, '#202127', 600, 'left', 'body', w * .28);
      text(c, money.format(amount), columns[2], cy, fs, '#202127', 500, 'right', 'mono', w * .17);
      const badge = w * .21;
      box(c, columns[3] - badge / 2, cy - 10, badge, 20, 10, unpaid ? '#ffecd3' : '#dcf4e8');
      text(c, unpaid ? pending : paid, columns[3], cy, fs, unpaid ? '#914311' : '#116241', 600, 'center', 'body', badge - 8);
    });
    if (t >= open && !filtered) {
      c.save();
      const top = y + fh + 4 - (1 - ease(t, open, open + .16)) * 7;
      c.shadowColor = '#13172144'; c.shadowBlur = 22; c.shadowOffsetY = 7;
      box(c, fx, top, fw, 98, 9, 'white', '#dfdedb');
      c.shadowColor = 'transparent';
      [all, paid, pending].forEach((label, i) => {
        const selected = i === 2 && t >= 2.12;
        if (selected) box(c, fx + 4, top + 5 + i * 30, fw - 8, 28, 5, '#ffe7d8');
        text(c, label, fx + 12, top + 19 + i * 30, small ? 11 : 13, '#191b22', 500, 'left', 'body', fw - 32);
        if (selected || (i === 0 && t < 2.12)) tick(c, fx + fw - 15, top + 19 + i * 30, 6, '#cb3e21');
      });
      c.restore();
    }
    if (t >= exportAt) {
      const py = small ? 275 : 265;
      const px = end - (small ? w : 340);
      box(c, px, py, end - px, 49, 8, saved ? '#e0f4e7' : '#f2efea');
      if (saved) tick(c, px + 21, py + 24, 10);
      else box(c, px + 15, py + 16, 12, 16, 3, '#717981');
      text(c, 'Q4-unpaid.csv', px + 40, py + 19, 13, '#181b22', 600);
      text(c, saved ? tr(`${rows.length} rows saved`, `已导出 ${rows.length} 行`, `Строк сохранено: ${rows.length}`) : tr('Exporting…', '正在导出…', 'Экспорт…'), end - 14, py + 19, 12, '#185744', 600, 'right');
      box(c, px + 40, py + 33, (end - px - 54) * ease(t, exportAt, done), 3, 1.5, '#168055');
    }
    const cursor = flight([0, right - 63, 28], [.56, right - 63, 28], [open, fx + fw - 17, y + 15, 9], [1.7, fx + fw - 17, y + 15],
      [2.25, fx + fw - 30, y + fh + 84], [filter, fx + fw - 30, y + fh + 84],
      [2.92, columns[2] + 14, ty + 38], [4.06, columns[2] + 14, ty + 25 + rowHeight * 2.6],
      [4.7, end - 18, y + 14, 14], [exportAt, end - 18, y + 14], [5.83, end - 33, ty + 17]);
    return { cursor, clicks: [open, filter, exportAt], step: t < .62 ? 0 : t < filter ? 1 : t < 4.1 ? 2 : 3,
      complete: saved, key: t < open ? tr('Existing session', '沿用登录状态', 'Текущий сеанс') : t < exportAt ? `Q4 · ${filtered ? pending : all}` : 'Q4-unpaid.csv' };
  }
};
