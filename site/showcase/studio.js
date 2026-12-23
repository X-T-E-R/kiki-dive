import { box, dot, ease, flight, gradient, path, progress, text, tr, trafficLights } from './paint.js';

// One closed cubic stroke. The pen and the ink use the same arc length, even around the ears.
const outline = `M230 97 C197 52 214 3 241 26 C257 38 260 67 260 87
  Q274 83 289 86 C300 38 340 4 353 28 C365 51 333 87 324 98
  C370 121 376 181 327 199 C345 217 339 241 325 247
  C342 266 310 278 288 262 Q273 265 254 260
  C226 275 203 260 216 245 Q197 225 217 198 C163 178 176 115 230 97Z`;
const contour = document.createElementNS('http://www.w3.org/2000/svg', 'path');
contour.setAttribute('d', outline);
const length = contour.getTotalLength();
const fur = '#fff5d9', line = '#482937', coral = '#ed4731';
const layers = tr(['Starlight', 'Blush', 'Rabbit', 'Twilight'], ['星光', '腮红', '兔子', '暮色'], ['Звёзды', 'Румянец', 'Кролик', 'Сумерки']);
const palette = [line, coral, '#ff9670', fur, '#ffcf5a', '#3c8086'];
const start = 1, close = 4.33, paint = 5.6, light = 7.05, save = 8.35;

function star(c, x, y, r, color) {
  c.save();
  c.translate(x, y);
  c.scale(r / 10, r / 10);
  path(c, 'M0-12Q1-1 10 0Q1 1 0 12Q-1 1-10 0Q-1-1 0-12', color);
  c.restore();
}

function sky(c) {
  box(c, 0, 0, 540, 290, 0, gradient(c, 0, 0, 60, 290, '#14273d', '#286170', '#ed975e'));
  for (let i = 1; i < 95; i++) dot(c, (i * 147.1) % 540, (i * i * 16.7) % 255, (i % 4) * .33 + .2, '#fde8bdab');
  dot(c, 269, 158, 117, gradient(c, 0, 41, 0, 255, '#ffe097', '#ffa55a', '#fb644c'));
  box(c, 146, 35, 246, 246, 123, null, '#ffdea179');
  path(c, 'M-5 206q28-41 65-13 15-20 50-18 26 1 44 36 35-5 72 43h124q12-47 58-52 39-70 91-28 63-85 105 0v116H-5', '#f5ae72');
  path(c, 'M-5 201q43-4 66 22 26-21 50-10 32-27 69 24 47-14 54 34h94q26-57 74-39 50-58 96-30 23-25 52-24v121H-5', '#f1784d');
  path(c, 'M-5 248q25-44 77-13 20-6 29 15 58-36 95 14l144 2q42-44 89-23 30-28 62-9 36-45 83-18v97H-5', '#954350');
  path(c, 'M60 290q6-32 46-22 34-40 75-9 18-27 57-12h76q51-36 77 8 46-21 65 9 37-9 51 26', '#ffce89');
  path(c, 'M123 290q40-40 68-22 29-22 68-12l69-5q43-4 53 22 36-15 57 17', '#ffeecc');
  c.beginPath(); c.ellipse(271, 258, 75, 10, 0, 0, 2 * Math.PI); c.fillStyle = '#d7775666'; c.fill();
  [[69, 122, 8], [397, 32, 6], [112, 44, 4], [476, 135, 7], [366, 103, 4]].forEach(([x, y, r]) => star(c, x, y, r, '#fff2b8'));
  path(c, 'M32 106l79-44-66 42zM379 116l114-63-96 57zM425 128l50-27-44 27z', '#ffe3ae9e');
}

function rabbit(c, t) {
  const stroke = progress(t, start, close);
  const reveal = ease(t, close - .12, close + .31);
  c.save();
  path(c, outline, '#ffefbf30', '#fff2d794', 1.6);
  c.setLineDash([length * stroke, length + 1]);
  path(c, outline, null, line, 4);
  c.setLineDash([]);
  c.globalAlpha *= reveal;
  path(c, 'M311 202Q347 182 362 193T403 177L392 209L406 219Q385 232 361 217T314 224Z', '#af222d', line, 3.5);
  path(c, outline, gradient(c, 198, 68, 325, 226, '#fffcec', fur, '#fbd5a7'), line, 4);
  path(c, 'M229 92C202 54 220 28 233 38Q247 46 249 90M299 89C307 52 340 27 343 37Q349 51 313 94', '#fc967b');
  path(c, 'M232 80Q214 28 233 44M311 80Q325 43 339 40', null, '#dd675f', 3);
  path(c, 'M187 160Q195 174 214 174Q222 131 269 151Q317 130 333 173Q352 172 356 151Q355 196 287 201Q200 205 187 160', '#fff9e8');
  path(c, 'M210 193Q258 205 310 191Q339 184 357 155Q350 191 322 198L331 219Q316 252 271 244Q231 243 218 217L223 198Z', '#e5a57a');
  for (const x of [231, 309]) {
    dot(c, x, 143, 10.4, '#422839');
    dot(c, x + 1, 146, 6, '#6c3638');
    dot(c, x - 3, 139, 3.8, '#fffdef');
    dot(c, x + 4, 146, 1.6, '#fff1c3');
  }
  path(c, 'M263 150Q270 147 277 150Q274 157 270 157T263 150', '#bc5751', line, 1.6);
  path(c, 'M258 158Q262 168 270 157Q277 167 283 158M197 153l-15-3M198 160l-17 2M342 152l15-4M341 160l18 1', null, line, 2.5);
  path(c, 'M224 196Q268 208 322 191Q339 197 329 211Q269 233 217 213Q209 200 224 196Z', coral, line, 3.5);
  path(c, 'M225 203Q264 217 322 199', null, '#ff9b50', 4);
  path(c, 'M238 215Q254 236 235 240Q221 241 216 226M304 214Q292 235 309 239Q326 240 332 224M216 245q13-12 32 3l6 12M288 262q6-25 37-15', fur, line, 3);
  path(c, 'M222 247l5 5M232 244l4 5M312 245l-3 5M321 246l-3 6', null, '#a76757', 2);
  path(c, 'M199 131Q205 118 223 114M268 95l11-1', null, 'white', 5);
  dot(c, 269, 218, 12, '#ffba39');
  star(c, 269, 218, 8, '#fff6c0');
  c.restore();
}

function illustration(c, t, layer = -1) {
  c.save();
  box(c, 0, 0, 540, 290, 0, '#252934');
  c.clip();
  if (layer < 0 || layer === 3) sky(c);
  if (layer < 0 || layer === 2) rabbit(c, t);
  if (layer < 0 || layer === 1) {
    [216, 324].forEach((x, i) => {
      const tap = i ? 6.09 : paint;
      c.save();
      c.globalAlpha = ease(t, tap, tap + .22);
      const blush = c.createRadialGradient(x, 165, 2, x, 165, 19);
      blush.addColorStop(0, '#ff7363'); blush.addColorStop(1, '#ff8b7400');
      dot(c, x, 165, 19, blush);
      for (const j of [-1, 0, 1]) path(c, `M${x + 6 * j} 162l-2 5`, null, '#ea5c49', 2);
      c.restore();
    });
  }
  if (layer < 1) {
    [[140, 111], [397, 81], [418, 148]].forEach(([x, y], i) => {
      const s = ease(t, light + i * .33, light + i * .33 + .2);
      star(c, x, y, 17 * s, '#ffde72');
      star(c, x, y, 9 * s, '#fffdec');
    });
  }
  c.restore();
}

function tools(c, t, small, selected) {
  const icons = ['M5 15L16 4Q19 1 21 4L10 17Q7 15 5 15M5 15Q2 15 2 21Q10 22 10 17', 'M4 17L15 6M12 5l7 7M15 7l4-4 2 2-4 4M4 17l-1 4 4-1 10-10', 'M3 14L15 2 22 9 10 21H9L3 15M8 10l7 6M8 21h14'];
  const picker = t >= close && t < paint - .4;
  icons.forEach((d, i) => {
    c.save();
    c.translate(small ? 16 + i * 36 : 82, small ? 39 : 90 + i * 63);
    const on = i === Number(picker);
    box(c, -4, -4, 32, 32, 7, on ? '#763628' : '#343842', on ? '#ff8d5c' : null);
    path(c, d, null, on ? '#ffe0cd' : '#c9cfda', 2);
    c.restore();
  });
  palette.forEach((color, i) => {
    const x = small ? 182 + 33 * i : 138, y = small ? 51 : 86 + 40 * i;
    dot(c, x, y, 11, color);
    box(c, x - 12, y - 12, 24, 24, 12, null, '#ffffff44');
    if (i === selected) box(c, x - 14, y - 14, 28, 28, 14, null, 'white', 2);
  });
}

export const studio = {
  prompt: tr('Draw a rabbit at sunset on my 4K canvas. Add rosy cheeks and a few stars.', '在我的 4K 画布上画一只黄昏里的小兔子，添上腮红，再点几颗星星。', 'Нарисуй кролика на закате в 4K. Добавь румянец и несколько звёзд.'),
  steps: tr(['Trace outline', 'Paint', 'Add stars', 'Save'], ['勾轮廓', '上色', '点星光', '保存'], ['Контур', 'Цвет', 'Звёзды', 'Сохранить']),
  duration: 10.8, poster: 8.65,
  frame(c, t, small) {
    const x = small ? 12 : 198, y = small ? 73 : 48, scale = small ? 350 / 540 : .97;
    const layer = t >= light - .4 ? 0 : t >= paint - .5 ? 1 : 2;
    const selected = t >= light - .55 ? 4 : t >= paint - .6 ? 2 : t >= close ? 3 : 0;
    const onPaper = (px, py) => [x + px * scale, y + py * scale];
    box(c, small ? 8 : 45, 9, small ? 358 : 990, 325, 12, '#1d2027', '#3b414a');
    if (!small) trafficLights(c, 68, 28);
    text(c, 'Twilight.psd  ·  3840 × 2160', small ? 18 : 195, small ? 23 : 28, small ? 10 : 12, '#dce1e9', 500, 'left', 'mono');
    text(c, t >= save ? tr('Saved', '已保存', 'Сохранено') : 'Studio 4K', small ? 353 : 1010, small ? 23 : 28, 12, t >= save ? '#7bebb7' : '#fff', 600, 'right');
    tools(c, t, small, selected);
    c.save(); c.translate(x, y); c.scale(scale, scale);
    illustration(c, t);
    c.restore();
    if (!small) text(c, tr('Layers', '图层', 'Слои'), 762, 65, 16, 'white', 600);
    layers.forEach((label, i) => {
      const left = small ? 15 + i * 87 : 748, top = small ? 268 : 88 + 58 * i;
      const active = i === layer;
      box(c, left, top, small ? 82 : 263, small ? 58 : 51, 7, active ? '#56352b' : '#292d35', active ? '#de6746' : null);
      c.save(); c.translate(left + (small ? 14 : 10), top + (small ? 6 : 10)); c.scale(.1, .1);
      illustration(c, t, i);
      c.restore();
      text(c, label, left + (small ? 41 : 80), top + (small ? 45 : 25), small ? 11 : 14, '#f7f3ed', 600, small ? 'center' : 'left');
      if (!small) {
        const color = [light, paint, start, 0][i] <= t ? '#b7bfcc' : '#575b66';
        c.save(); c.translate(left + 240, top + 25);
        path(c, 'M-9 0Q0-12 9 0Q0 12-9 0Z', null, color);
        dot(c, 0, 0, 3, color); c.restore();
      }
    });
    const first = onPaper(230, 97);
    const brush = small ? [28, 51] : [94, 102];
    const colorPick = small ? [248, 51] : [138, 166];
    const gold = small ? [314, 51] : [138, 246];
    const move = flight([0, ...onPaper(56, 135)], [.45, ...brush], [.58, ...brush], [start, ...first], [close, ...first],
      [5, ...colorPick, 22], [paint, ...onPaper(216, 165)], [6.09, ...onPaper(324, 165)], [6.58, ...gold, 32],
      [light, ...onPaper(140, 111)], [light + .33, ...onPaper(397, 81), 24], [light + .66, ...onPaper(418, 148)], [save, ...onPaper(468, 195)]);
    const cursor = time => {
      if (time < start || time >= close) return move(time);
      const p = contour.getPointAtLength(length * progress(time, start, close));
      return onPaper(p.x, p.y);
    };
    const key = t < start ? 'B' : t < close ? `stroke  ·  ${Math.round(progress(t, start, close) * 100)}%` : t < paint - .4 ? 'I' : t < save ? 'B' : 'Ctrl+S';
    return { cursor, clicks: [.45, 5, paint, 6.09, 6.58, light, light + .33, light + .66], key, step: t < close ? 0 : t < light - .55 ? 1 : t < save ? 2 : 3, complete: t >= save };
  }
};
