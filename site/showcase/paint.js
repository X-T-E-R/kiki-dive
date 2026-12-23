// All mock screens use the same stage coordinates for artwork, input and HUD.
const lang = document.documentElement.lang.split('-')[0];
export const tr = (en, zh, ru) => ({ en, zh, ru })[lang];
export const clamp = x => Math.min(1, Math.max(0, x));
export const progress = (t, a, b) => clamp((t - a) / (b - a));
export function ease(t, a, b) {
  const x = progress(t, a, b);
  return x * x * (3 - 2 * x);
}

// [arrival time, x, y, optional lift] — idle beats repeat the target point.
export function flight(...points) {
  return t => {
    for (let i = 1; i < points.length; i++) {
      const [end, x, y, lift = 0] = points[i];
      if (t > end) continue;
      const [start, x0, y0] = points[i - 1];
      const s = ease(t, start, end);
      return [x0 + (x - x0) * s, y0 + (y - y0) * s - lift * 4 * s * (1 - s)];
    }
    return points.at(-1).slice(1, 3);
  };
}

const styles = getComputedStyle(document.documentElement);
const fonts = Object.fromEntries(['body', 'display', 'mono'].map(k => [k, styles.getPropertyValue(`--font-${k}`).trim()]));
export function text(c, value, x, y, size, color, weight = 500, align = 'left', font = 'body', maxWidth = 1080) {
  c.font = `${weight} ${size}px ${fonts[font]}`;
  c.textAlign = align;
  c.textBaseline = 'middle';
  c.fillStyle = color;
  c.fillText(value, x, y, maxWidth);
}

export function box(c, x, y, w, h, r, fill, stroke, line = 1) {
  c.beginPath();
  c.roundRect(x, y, w, h, r);
  if (fill) { c.fillStyle = fill; c.fill(); }
  if (stroke) { c.strokeStyle = stroke; c.lineWidth = line; c.stroke(); }
}

export function dot(c, x, y, r, color) {
  c.beginPath();
  c.arc(x, y, r, 0, Math.PI * 2);
  c.fillStyle = color;
  c.fill();
}

export function path(c, d, fill, stroke, width = 1.5) {
  const shape = new Path2D(d);
  if (fill) { c.fillStyle = fill; c.fill(shape); }
  if (stroke) { c.strokeStyle = stroke; c.lineWidth = width; c.stroke(shape); }
}

export function gradient(c, x, y, x2, y2, ...colors) {
  const g = c.createLinearGradient(x, y, x2, y2);
  colors.forEach((color, i) => g.addColorStop(i / (colors.length - 1), color));
  return g;
}

export function tick(c, x, y, r, fill = '#148255', color = 'white') {
  c.save();
  c.translate(x, y);
  c.scale(r / 10, r / 10);
  dot(c, 0, 0, 10, fill);
  path(c, 'M-4.6 0l3.2 3.4L5 -3.3', null, color, 2.4);
  c.restore();
}

export function trafficLights(c, x, y) {
  ['#ff7867', '#ffc558', '#5acd85'].forEach((color, i) => dot(c, x + i * 13, y, 4, color));
}

// Metal rim, hole-punch camera, radios and gesture bar. Coordinates inside: 180 × 360.
export function handset(c, x, y, width, draw) {
  c.save();
  c.translate(x, y);
  c.scale(width / 180, width / 180);
  const edge = gradient(c, 0, 0, 135, 370, '#727887', '#e7e6df', '#57595f', '#3a3e47', '#c0c4ce', '#505158');
  box(c, 177, 74, 5, 43, 2, '#b1afab');
  box(c, 177, 130, 5, 23, 2, '#b1afab');
  box(c, 0, 0, 180, 360, 27, '#0a0b0e', edge, 2.8);
  box(c, 5, 5, 170, 350, 22, '#fbfaf6');
  c.clip();
  draw(c);
  dot(c, 90, 16, 4.1, '#111317');
  dot(c, 91, 15, 1.4, '#40465b');
  text(c, '9:41', 20, 18, 9, '#181a21', 600);
  path(c, 'M127 21l7-7v7z M137 16q5-4 10 0l-5 6z', '#181a21');
  box(c, 150, 15, 10, 6, 1.5, '#181a21');
  box(c, 160, 17, 1, 2, .5, '#181a21');
  box(c, 63, 345, 54, 3, 2, '#17181a');
  c.restore();
}
