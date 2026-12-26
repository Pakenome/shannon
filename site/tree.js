// A tree that shows how the database treats writes. It is a drawing, not the database.
// Orange leaves wait for the disk, green ones are durable.
document.documentElement.classList.add("js");
const canvas = document.querySelector("canvas");
const ctx = canvas.getContext("2d");
const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
const TAU = Math.PI * 2;

let seed = 1882;
const rand = () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};
const between = (a, b) => a + (b - a) * rand();
const clamp = (x) => Math.min(1, Math.max(0, x));
const ease = (x) => 1 - (1 - clamp(x)) ** 3;
const mix = (a, b, t) => `rgb(${a.map((v, i) => Math.round(v + (b[i] - v) * t)).join()})`;

// Lengths are in radii of the disk.
const DEPTH = 7;
const leaves = [];
function branch(depth, angle, length, width) {
  const node = { depth, angle, length, width, bend: between(-0.16, 0.16), phase: between(0, TAU), born: depth * 0.3 + between(0, 0.25), kids: [], leaves: [] };
  if (depth >= DEPTH - 2) {
    // Fewer on small screens, to be light on phones.
    const count = depth < DEPTH ? 1 : innerWidth > 800 ? 3 : 2;
    for (let i = 0; i < count; i++) {
      const leaf = {
        at: depth === DEPTH ? 1 - i * 0.38 : between(0.4, 0.9),
        turn: i === 0 && depth === DEPTH ? between(-0.4, 0.4) : (i % 2 ? 1 : -1) * between(0.6, 1.2),
        size: between(0.105, 0.165), green: Math.floor(rand() * 3), phase: between(0, TAU),
        state: "ok", scale: 0, tone: 1, light: 1, glow: 0, delay: node.born + between(0.5, 1.6), x: 0, y: 0, angle: 0, fall: null,
      };
      node.leaves.push(leaf);
      leaves.push(leaf);
    }
  }
  if (depth < DEPTH) {
    const spread = depth === 0 ? 0.52 : between(0.3, 0.5);
    const lean = between(-0.12, 0.12);
    const turns = depth === 0 ? [-spread, 0.04, spread] : [-spread, spread];
    for (const turn of turns) {
      node.kids.push(branch(depth + 1, turn + lean, (depth === 0 ? 0.42 : length * between(0.74, 0.9)), width * (depth === 0 ? 0.6 : 0.7)));
    }
  }
  return node;
}
const root = branch(0, 0.03, 0.78, 0.125);

function sprite(body, shade, vein) {
  const image = document.createElement("canvas");
  image.width = 160;
  image.height = 90;
  const c = image.getContext("2d");
  c.translate(4, 45);
  const shape = () => { c.beginPath(); c.moveTo(12, 0); c.bezierCurveTo(30, -44, 92, -46, 150, -4); c.bezierCurveTo(110, 40, 42, 46, 12, 0); };
  shape();
  c.fillStyle = body;
  c.fill();
  c.save();
  c.clip();
  c.fillStyle = shade;
  c.beginPath();
  c.moveTo(0, 2);
  c.quadraticCurveTo(80, -8, 156, -4);
  c.lineTo(156, 60);
  c.lineTo(0, 60);
  c.fill();
  c.restore();
  c.strokeStyle = vein;
  c.lineCap = "round";
  c.lineWidth = 4;
  c.beginPath();
  c.moveTo(0, 2);
  c.quadraticCurveTo(80, -8, 132, -4);
  for (const x of [46, 74, 102]) { c.moveTo(x, -3); c.lineTo(x + 20, -20); c.moveTo(x - 6, -2); c.lineTo(x + 16, 15); }
  c.stroke();
  return image;
}
const GREEN = [sprite("#52b485", "#36966d", "#1c6457"), sprite("#7cc58c", "#52a878", "#247666"), sprite("#2f9270", "#237a62", "#0f4f45")];
const ORANGE = sprite("#f58a3c", "#dc6a1d", "#8f3b0a");
const NIGHT = sprite("#12332e", "#0d2723", "#081a17");
const GLOW = sprite("#fff3b8", "#ffe07a", "#b98a1b");

let width, height, radius, cx, cy, baseY;
function resize() {
  const ratio = Math.min(devicePixelRatio || 1, 2);
  width = canvas.clientWidth;
  height = canvas.clientHeight;
  canvas.width = width * ratio;
  canvas.height = height * ratio;
  ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
  const wide = width > 800;
  radius = wide ? Math.min(height * 0.37, width * 0.22) : Math.min(width * 0.43, height * 0.22);
  cx = width * (wide ? 0.735 : 0.5);
  cy = height * (wide ? 0.47 : 0.73);
  baseY = Math.max(height + 10, cy + radius * 1.5);
}

let time = 0;
let mode = 0;
let since = 0;
let light = 1;
let power = true;
let wind = 0;
let gust = 0;
let sweep = -1;
let nextWrite = 4.5;
let nextSync = 6.5;
let order = leaves;

const waiting = () => leaves.filter((leaf) => leaf.state === "wait");
/** Leaves that fell come back as new writes. */
function write(count) {
  for (let i = 0; i < count; i++) {
    const free = leaves.filter((leaf) => leaf.state === "none");
    const from = free.length ? free : leaves.filter((leaf) => leaf.state === "ok");
    const leaf = from[Math.floor(Math.random() * from.length)];
    Object.assign(leaf, { state: "wait", scale: still ? 1 : 0, tone: 0, light: 1, delay: time + (still ? 0 : Math.random() * 1.4), fall: null });
  }
}
function confirm(leaf) { leaf.state = "ok"; }
function sync() {
  if (still) waiting().forEach(confirm);
  else if (sweep < 0) sweep = 0;
}
function cut() {
  power = false;
  sweep = -1;
  for (const leaf of waiting()) {
    leaf.state = "none";
    if (!still && leaf.scale > 0.05) leaf.fall = { x: leaf.x, y: leaf.y, angle: leaf.angle, spin: (Math.random() - 0.5) * 3, wait: Math.random() * 0.9, age: 0 };
  }
}

function enter(next) {
  mode = next;
  since = 0;
  if (mode !== 3) power = true;
  if (mode === 0) { nextWrite = Math.max(nextWrite, time + 1); nextSync = Math.max(nextSync, time + 3); }
  if (mode === 1) write(Math.max(0, 70 - waiting().length));
  if (mode === 2) { if (waiting().length < 20) write(50); if (still) sync(); }
  if (mode === 3) { if (waiting().length < 20) write(50); if (still) cut(); }
  if (mode === 4 || mode === 5) sync();
  if (still) { step(10); draw(); }
}

function step(dt) {
  time += dt;
  since += dt;
  gust *= Math.exp(-dt * 1.6);
  wind += (gust - wind) * Math.min(1, dt * 4);
  if (!still) {
    if (mode === 0 && time > nextWrite) { write(5); nextWrite = time + 0.7; }
    if (mode === 0 && time > nextSync) { sync(); nextSync = time + 4; }
    if (mode === 2 && since > 1.7 && since - dt <= 1.7) sync();
    if (mode === 3 && since > 1.5 && since - dt <= 1.5) cut();
    if (mode === 4 && since > 2.6 && since - dt <= 2.6) sync();
  }
  light += ((power ? 1 : 0) - light) * Math.min(1, dt * (power ? 1.6 : 14));
  if (sweep >= 0) {
    const before = sweep;
    sweep += dt / 1.5;
    for (const leaf of waiting()) {
      const at = (Math.atan2(leaf.y - cy, leaf.x - cx) + TAU * 1.25) % TAU / TAU;
      if ((at >= before && at < sweep) || sweep >= 1) confirm(leaf);
    }
    if (sweep >= 1.25) sweep = -1;
  }
  const scan = mode === 5 && !still ? (since % 5) / 4 : -1;
  order.forEach((leaf, i) => {
    const shown = leaf.state !== "none" && time > leaf.delay;
    leaf.scale += ((shown ? 1 : 0) - leaf.scale) * Math.min(1, dt * (leaf.state === "none" ? 60 : 5));
    leaf.tone += ((leaf.state === "ok" ? 1 : 0) - leaf.tone) * Math.min(1, dt * 7);
    // The light comes back from the bottom up, as the log is read again.
    const rise = power ? clamp((baseY - leaf.y) / (radius * 2.7)) * 1.8 : 0;
    const on = power && (mode !== 4 || since > rise);
    leaf.light += ((on ? 1 : 0) - leaf.light) * Math.min(1, dt * (on ? 6 : 14));
    const from = i / order.length;
    const chosen = still && mode === 5 && from > 0.35 && from < 0.6;
    const near = chosen ? 1 : scan < 0 ? 0 : clamp(1 - Math.abs(from - scan) * 14);
    leaf.glow += (near - leaf.glow) * Math.min(1, dt * 12);
    if (leaf.fall) {
      const fall = leaf.fall;
      if ((fall.wait -= dt) < 0) {
        fall.age += dt;
        fall.y += dt * (60 + 130 * clamp(fall.age)) * radius / 300;
        fall.x += Math.sin(fall.age * 3 + leaf.phase) * dt * 70 * radius / 300;
        fall.angle += fall.spin * dt;
        if (fall.y > height + 60) leaf.fall = null;
      }
    }
  });
}

function drawLeaf(leaf, x, y, angle, scale) {
  if (scale < 0.02) return;
  const long = leaf.size * radius * scale * (1 + leaf.glow * 0.45);
  const tall = long * 0.5625;
  const paint = (image, alpha) => {
    if (alpha < 0.01) return;
    ctx.globalAlpha = alpha;
    ctx.drawImage(image, 0, -tall / 2, long, tall);
  };
  ctx.save();
  ctx.translate(x, y);
  ctx.rotate(angle);
  if (leaf.fall) paint(ORANGE, 1);
  else {
    paint(ORANGE, leaf.tone < 0.99 ? 1 : 0);
    paint(GREEN[leaf.green], leaf.tone);
    paint(NIGHT, 1 - leaf.light);
    paint(GLOW, leaf.glow);
  }
  ctx.restore();
}

const wood = [];
function place(node, x, y, angle) {
  const grown = still ? 1 : ease((time - node.born) / 0.9);
  if (grown <= 0) { node.leaves.forEach((leaf) => { leaf.scale = 0; }); return; }
  const sway = still ? 0 : (Math.sin(time * 0.9 + node.phase) * 0.008 + Math.sin(time * 0.37) * 0.006 + wind * 0.035) * (node.depth + 0.4);
  const heading = angle + node.angle + sway;
  const long = node.length * radius * grown;
  const middle = heading - node.bend;
  const mx = x + Math.sin(middle) * long * 0.55;
  const my = y - Math.cos(middle) * long * 0.55;
  const ex = x + Math.sin(heading) * long;
  const ey = y - Math.cos(heading) * long;
  wood.push([x, y, mx, my, ex, ey, node.width * radius * grown]);
  for (const leaf of node.leaves) {
    leaf.x = x + (ex - x) * leaf.at;
    leaf.y = y + (ey - y) * leaf.at;
    leaf.angle = heading - Math.PI / 2 + leaf.turn + (still ? 0 : Math.sin(time * 1.9 + leaf.phase) * (0.07 + Math.abs(wind) * 0.12));
  }
  // Branches turn a little back to the light.
  for (const kid of node.kids) place(kid, ex, ey, heading * 0.9);
}

function drawDisk() {
  const grown = still ? 1 : ease(time / 1.1);
  ctx.fillStyle = mix([5, 18, 16], [206, 234, 192], light);
  ctx.beginPath();
  ctx.arc(cx, cy, radius * grown, 0, TAU);
  ctx.fill();
  // Tracks of the disk, with gaps that show it turning.
  ctx.strokeStyle = mix([10, 32, 28], [178, 216, 166], light);
  ctx.lineWidth = Math.max(1, radius * 0.006);
  for (let i = 1; i < 7; i++) {
    const turn = time * (0.05 + i * 0.012) + i * 1.7;
    ctx.beginPath();
    ctx.arc(cx, cy, radius * grown * (0.3 + i * 0.105), turn, turn + TAU * 0.86);
    ctx.stroke();
  }
  if (sweep >= 0) {
    const from = -Math.PI / 2;
    const fade = 1 - clamp((sweep - 1) / 0.25);
    ctx.globalAlpha = fade;
    ctx.strokeStyle = "#f58a3c";
    ctx.lineWidth = radius * 0.035;
    ctx.beginPath();
    ctx.arc(cx, cy, radius * 1.045, from, from + TAU * clamp(sweep));
    ctx.stroke();
    ctx.globalAlpha = 1;
  }
}

function draw() {
  ctx.fillStyle = mix([2, 9, 8], [11, 48, 42], light);
  ctx.fillRect(0, 0, width, height);
  drawDisk();
  wood.length = 0;
  place(root, cx - radius * 0.03, baseY, 0);
  ctx.lineCap = "round";
  ctx.strokeStyle = mix([8, 26, 23], [24, 84, 73], light);
  for (const [x, y, mx, my, ex, ey, thick] of wood) {
    ctx.lineWidth = Math.max(0.8, thick);
    ctx.beginPath();
    ctx.moveTo(x, y);
    ctx.quadraticCurveTo(mx, my, ex, ey);
    ctx.stroke();
  }
  for (const leaf of leaves) if (leaf.glow < 0.05 && !leaf.fall) drawLeaf(leaf, leaf.x, leaf.y, leaf.angle, leaf.scale);
  for (const leaf of leaves) if (leaf.glow >= 0.05 && !leaf.fall) drawLeaf(leaf, leaf.x, leaf.y, leaf.angle, leaf.scale);
  for (const leaf of leaves) if (leaf.fall) drawLeaf(leaf, leaf.fall.x, leaf.fall.y, leaf.fall.angle, 1);
  ctx.globalAlpha = 1;
}

let paused = false;
let visible = true;
let last = 0;
let frame = 0;
function loop(now) {
  step(Math.min(0.05, (now - last) / 1000));
  last = now;
  draw();
  frame = requestAnimationFrame(loop);
}
function run() {
  cancelAnimationFrame(frame);
  if (still || paused || !visible) return;
  last = performance.now();
  frame = requestAnimationFrame(loop);
}

resize();
time = still ? 60 : 0;
if (still) leaves.forEach((leaf) => { leaf.scale = 1; });
// The order of the keys is the order of the leaves, from left to right.
{ const now = time; time = 60; place(root, cx, baseY, 0); time = now; }
order = [...leaves].sort((a, b) => a.x - b.x);
draw();
run();

addEventListener("resize", () => { resize(); draw(); });
addEventListener("pointermove", (event) => { gust = Math.max(-1.6, Math.min(1.6, gust + event.movementX * 0.012)); }, { passive: true });
document.addEventListener("visibilitychange", run);

new IntersectionObserver(([entry]) => { visible = entry.isIntersecting; run(); }).observe(canvas);
const scenes = [...document.querySelectorAll(".scene")];
const texts = scenes.map((scene) => scene.firstElementChild);
document.querySelector(".stage").append(...texts);
const watch = new IntersectionObserver((entries) => {
  for (const entry of entries) {
    if (!entry.isIntersecting) continue;
    const current = scenes.indexOf(entry.target);
    texts.forEach((text, i) => text.classList.toggle("on", i === current));
    enter(current);
  }
}, { rootMargin: "-50% 0px -49% 0px" });
scenes.forEach((scene) => watch.observe(scene));

const reveal = new IntersectionObserver((entries) => {
  for (const entry of entries) if (entry.isIntersecting) { entry.target.classList.add("seen"); reveal.unobserve(entry.target); }
}, { rootMargin: "0px 0px -12% 0px" });
document.querySelectorAll(".reveal").forEach((item) => reveal.observe(item));

const button = document.querySelector(".pause");
button.hidden = still;
button.addEventListener("click", () => {
  paused = !paused;
  button.textContent = paused ? button.dataset.play : button.dataset.pause;
  run();
});
