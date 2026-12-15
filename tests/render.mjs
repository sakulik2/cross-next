// 前端渲染测试。零依赖，`node tests/render.mjs` 直接跑。
//
// 抓的是运行时错误 —— 尤其是 ReferenceError。这类 bug 静态检查看不出来，而且很致命：
// render() 中途抛异常会让它后面的全部更新静默失效（曾经因此同时坏掉图标和封面）。
//
// 做法是把页面的 <script> 抽出来，在 stub DOM 下 eval，然后拿各种状态调 render()。

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import assert from "node:assert/strict";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

// ---- 最小 DOM stub ----
// 页面每用一个新的 DOM API，这里就得跟着补。漏了会得到假失败 ——
// 开发这套测试时就分别撞上过 document.documentElement 和元素的 addEventListener。
// 监听器要记下来而不是丢掉：进度条冻结那个 bug 出在事件处理里，不在 render() 里，
// 只调 render() 测不到它。记下来测试才能真的派发一次 pointerdown/pointerup。
const el = () => ({
  textContent: "",
  hidden: false,
  value: 0,
  disabled: false,
  onclick: null,
  classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
  attrs: new Map(),
  setAttribute(key, value) { this.attrs.set(key, String(value)); },
  getAttribute(key) { return this.attrs.get(key) ?? null; },
  hasAttribute(key) { return this.attrs.has(key); },
  style: { setProperty() {} },
  _on: {},
  addEventListener(type, fn) {
    (this._on[type] ??= []).push(fn);
  },
  fire(type, ev = {}) {
    (this._on[type] || []).forEach((fn) => fn.call(this, ev));
  },
});

const nodes = {};
// 暴露给 eval 里的断言用 —— 有些用例要检查元素的最终状态，不只是「没抛异常」。
globalThis.__nodes = nodes;
globalThis.document = {
  getElementById: (id) => (nodes[id] ??= el()),
  querySelector: () => el(),
  body: el(),
  documentElement: el(),
  hidden: false,
  createElement: () => ({
    width: 0,
    height: 0,
    getContext: () => ({
      drawImage() {},
      // 全零像素，pickColors 应走「无主色」分支
      getImageData: () => ({ data: new Uint8Array(16 * 16 * 4) }),
    }),
  }),
};
const storage = () => {
  const data = new Map();
  return { getItem: k => data.get(k) ?? null, setItem: (k, v) => data.set(k, v) };
};
globalThis.localStorage = storage();
globalThis.sessionStorage = storage();
localStorage.setItem("cross-next-token", "tok");
globalThis.location = { href: "http://x.test/", pathname: "/", hash: "" };
globalThis.history = { replaceState() {} };
globalThis.URL = class extends URL {
  static createObjectURL() {
    globalThis.__blobsCreated++;
    return "blob:" + globalThis.__blobsCreated;
  }
  // 封面换图要显式释放旧的 blob URL，测试靠这两个计数验证收支平衡。
  static revokeObjectURL() {
    globalThis.__blobsRevoked++;
  }
};
globalThis.__blobsCreated = 0;
globalThis.__blobsRevoked = 0;
globalThis.Image = class {
  set src(v) {
    this._s = v;
    setTimeout(() => this.onload?.(), 0);
  }
  get src() {
    return this._s;
  }
};
// ETag 可变：封面的「同一张图就不重绘」和「换图要释放旧 blob」两条都依赖它变化。
globalThis.__etag = '"etag"';
globalThis.fetch = async () => ({
  ok: true,
  status: 200,
  headers: { get: () => globalThis.__etag },
  blob: async () => ({ size: 10 }),
  json: async () => ({}),
});
// window 级监听器同样要记下来 —— pointerup 的解除逻辑挂在这里。
const winOn = {};
globalThis.addEventListener = (type, fn) => {
  (winOn[type] ??= []).push(fn);
};
globalThis.__fireWindow = (type, ev = {}) => {
  (winOn[type] || []).forEach((fn) => fn(ev));
};
const intervals = new Map();
globalThis.setInterval = (fn, ms) => intervals.set(ms, fn);
// 进度条插值要用。now 可推进，这样才能验证播放中的外推。
let fakeNow = 1000;
globalThis.performance = { now: () => fakeNow };
globalThis.__advance = (ms) => { fakeNow += ms; };
globalThis.requestAnimationFrame = () => 0;
// pointerup 的解除是延迟一拍做的，测试要能把它推进完。
globalThis.__timers = [];
const realSetTimeout = globalThis.setTimeout;
globalThis.setTimeout = (fn, ms) => {
  // 0ms 的留给 Image.onload 之类的真异步，其余记下来由测试显式跑。
  if (ms) { globalThis.__timers.push(fn); return fn; }
  return realSetTimeout(fn, ms);
};
const realClearTimeout = globalThis.clearTimeout;
globalThis.clearTimeout = (id) => {
  if (typeof id === "function") globalThis.__timers = globalThis.__timers.filter(fn => fn !== id);
  else realClearTimeout(id);
};
globalThis.__runTimers = () => {
  const ts = globalThis.__timers;
  globalThis.__timers = [];
  ts.forEach((fn) => fn());
};

// ---- 抽出页面脚本 ----
const html = readFileSync(join(root, "web", "index.html"), "utf8");
// 不匹配行尾换行：git 的 autocrlf 在 Windows 上会把文件检出成 CRLF，
// 写死 \n 会匹配不上。
const match = html.match(/<script>([\s\S]*?)<\/script>/);
if (!match) {
  console.error("在 web/index.html 里找不到 <script> 块");
  process.exit(1);
}
// 去掉启动时的轮询，否则测试一加载就开始打接口。
// `\r?` 同样是为了兼容 autocrlf 检出的 CRLF。
const page = match[1]
  .replace(/^  poll\(\);\r?$/m, "")
  .replace(/^setInterval\(poll, 1000\);\r?$/m, "");

// ---- 用例 ----
// 覆盖 render() 的每个分支。字段形状对齐 /api/state 的真实输出。
const cases = [
  ["无会话", { present: false }],
  ["mediakey 有音量", { present: true, mode: "mediakey", volume: 0.5, muted: false }],
  ["mediakey 无音量", { present: true, mode: "mediakey", volume: null, muted: null }],
  ["smtc 有进度", {
    present: true, mode: "smtc", matched: true, playing: true,
    title: "歌", artist: "手", album: "辑", artTag: "a",
    volume: 0.7, muted: false, position: 45.2, duration: 210.5, canSeek: true,
  }],
  ["smtc 无时间轴", {
    present: true, mode: "smtc", matched: true, playing: true, title: "歌", artTag: "b",
    volume: 0.7, muted: false, position: null, duration: null, canSeek: false,
  }],
  // 直播流会报这个：EndTime <= StartTime，服务端降级为 duration 0/null
  ["duration 为 0", {
    present: true, mode: "smtc", matched: true, playing: true, title: "歌", artTag: "c",
    position: 0, duration: 0, canSeek: false,
  }],
  // 会话可以既有时间轴又不允许 seek
  ["不可 seek 有进度", {
    present: true, mode: "smtc", matched: true, playing: false, title: "歌", artTag: "d",
    position: 10, duration: 100, canSeek: false,
  }],
  ["暂停中", {
    present: true, mode: "smtc", matched: true, playing: false, title: "歌", artTag: "e",
    position: 99.9, duration: 100, canSeek: true,
  }],
  ["未锁定 target", {
    present: true, mode: "smtc", matched: false, aumid: "Other.exe", playing: true,
    title: "x", artTag: "f", volume: 0.3, muted: true,
  }],
  ["服务端报错", { error: "SMTC 初始化失败" }],
  // 缺字段不该抛异常 —— 服务端出错时可能只回一部分
  ["缺字段容错", { present: true, mode: "smtc", matched: true }],
];

// 测试代码必须追加到同一个 eval 字符串里：页面是 "use strict"，严格模式下
// eval 内的函数声明只在该 eval 作用域可见，分开写会得到 render is not defined。
const suite = `
let failed = 0;
const cases = ${JSON.stringify(cases)};

for (const [name, state] of cases) {
  try {
    render(state);
    console.log("  ok    " + name);
  } catch (e) {
    console.log("  FAIL  " + name + ": " + e.constructor.name + ": " + e.message);
    failed++;
  }
}

// fmtTime 的边界
const times = [[0,"0:00"], [5,"0:05"], [65,"1:05"], [3599,"59:59"], [-1,"0:00"], [NaN,"0:00"]];
let timeBad = 0;
for (const [input, want] of times) {
  const got = fmtTime(input);
  if (got !== want) {
    console.log("  FAIL  fmtTime(" + input + ") = " + got + "，期望 " + want);
    timeBad++;
  }
}
if (timeBad === 0) console.log("  ok    fmtTime 六个边界");
failed += timeBad;

// canSeek 在定位上是诚实的，报 false 就必须禁用滑杆。
//
// 这条曾经是反的（"能力位不可信，不该照它禁用"），依据是一条错误的实测记录。
// 真机复验结果：QQ音乐 报 IsPlaybackPositionEnabled=false，而
// TryChangePlaybackPositionAsync 回 accepted=true 却**位置分毫不动**
// （186.4s 要求跳到 96.6s，两秒后 189.1s，三次一致）。
// 留着滑杆的结果就是用户拖完弹回去、且没有任何提示 —— 那就是"拖进度条没用"这个 bug。
try {
  render({ present: true, mode: "smtc", matched: true, playing: true,
           title: "歌", artTag: "s1", position: 30, duration: 200, canSeek: false });
  const bar = globalThis.__nodes["seekBar"];
  const note = globalThis.__nodes["note"];
  let bad = 0;
  if (!bar.disabled) {
    console.log("  FAIL  canSeek=false 时滑杆仍可拖 —— 拖了必然弹回去，且不给提示");
    bad++;
  }
  // 光禁用不解释，用户只会以为进度条坏了。
  if (!note.textContent.includes("不支持拖动")) {
    console.log("  FAIL  滑杆禁用了却没说明原因：note = " + note.textContent);
    bad++;
  }
  if (!bad) console.log("  ok    canSeek=false 时禁用滑杆并说明原因");
  failed += bad;
} catch (e) {
  console.log("  FAIL  canSeek=false 时禁用滑杆: " + e.message);
  failed++;
}

// canSeek=true 时不能反过来误禁 —— 支持定位的播放器必须照常能拖。
try {
  render({ present: true, mode: "smtc", matched: true, playing: true,
           title: "歌", artTag: "s2", position: 30, duration: 200, canSeek: true });
  if (globalThis.__nodes["seekBar"].disabled) {
    console.log("  FAIL  canSeek=true 时滑杆被禁用了");
    failed++;
  } else {
    console.log("  ok    canSeek=true 仍可拖动");
  }
} catch (e) {
  console.log("  FAIL  canSeek=true 仍可拖动: " + e.message);
  failed++;
}

// 原地点一下进度条（pointerdown 后没有 change）不该让进度条永久冻结。
//
// 这是实际发生过的 bug：seekDragging 只在 change 里清，而值没变时 change 不触发，
// 于是标志永久卡在 true，paint() 从此直接返回。表现是 elapsed 冻在按下那一刻、
// total 仍随轮询更新，换歌后就成了 3:41/2:01 —— 前半截还是上一首的进度。
//
// 必须真的派发事件：bug 在事件处理里，只调 render() 测不到。
try {
  const bar = globalThis.__nodes["seekBar"];
  const elapsed = globalThis.__nodes["elapsed"];

  render({ present: true, mode: "smtc", matched: true, playing: true,
           title: "长的", artTag: "t-long", position: 221, duration: 332, canSeek: false });
  const frozen = elapsed.textContent;

  // 原地按下再松开，不改变 value，所以不会有 change 事件。
  bar.fire("pointerdown");
  globalThis.__fireWindow("pointerup");
  globalThis.__runTimers(); // 跑掉解除标志的那一拍

  // 换一首短歌。若标志还卡着，elapsed 会留在上一首的 3:41。
  render({ present: true, mode: "smtc", matched: true, playing: true,
           title: "短的", artTag: "t-short", position: 3, duration: 121, canSeek: false });

  if (elapsed.textContent === frozen) {
    console.log("  FAIL  原地点击后进度条冻结：换歌了 elapsed 仍是 " + frozen);
    failed++;
  } else {
    console.log("  ok    原地点击不会冻结进度条");
  }
} catch (e) {
  console.log("  FAIL  原地点击不会冻结进度条: " + e.constructor.name + ": " + e.message);
  failed++;
}

// 轮询的小偏差要平滑吸收，不能让进度条每秒往回抽一下。
//
// 新快照几乎总比本地插值略小（网络延迟、两边时钟误差），直接覆盖就是一秒一回跳。
// 本地已推到 101.0s，新值 100.8s：立刻退到 1:40 就是回跳。
try {
  const bar = globalThis.__nodes["seekBar"];
  const elapsed = globalThis.__nodes["elapsed"];
  render({ present: true, mode: "smtc", matched: true, playing: true,
           title: "平滑", artTag: "sm", position: 100, duration: 200, canSeek: true });
  globalThis.__advance(1000);
  paint();
  const before = bar.value;
  render({ present: true, mode: "smtc", matched: true, playing: true,
           title: "平滑", artTag: "sm", position: 100.8, duration: 200, canSeek: true });
  let bad = 0;
  if (bar.value < before || elapsed.textContent !== "1:41") {
    console.log("  FAIL  小偏差回跳：" + before + " -> " + bar.value + "，elapsed = " + elapsed.textContent);
    bad++;
  }
  // 纠偏衰减完后应回到服务端的时间线上：100.8 + 0.6 = 101.4s -> 507。
  globalThis.__advance(600);
  paint();
  if (bar.value !== 507) {
    console.log("  FAIL  纠偏没有收敛到服务端位置：value = " + bar.value + "，期望 507");
    bad++;
  }
  if (!bad) console.log("  ok    小偏差平滑吸收、不回跳");
  failed += bad;
} catch (e) {
  console.log("  FAIL  小偏差平滑吸收: " + e.constructor.name + ": " + e.message);
  failed++;
}

// 大偏差（别处拖了进度）必须立刻跳过去，不能慢慢挪。
try {
  const bar = globalThis.__nodes["seekBar"];
  render({ present: true, mode: "smtc", matched: true, playing: true,
           title: "平滑", artTag: "sm", position: 150, duration: 200, canSeek: true });
  if (bar.value !== 750) {
    console.log("  FAIL  大偏差没有硬跳：value = " + bar.value + "，期望 750");
    failed++;
  } else {
    console.log("  ok    大偏差立即跳转");
  }
} catch (e) {
  console.log("  FAIL  大偏差立即跳转: " + e.constructor.name + ": " + e.message);
  failed++;
}

// parseToken 要「怎么粘都行」。用户手边最容易复制到的是 config.json 里的那一行，
// 要求他们手工剥引号纯属刁难。
const TOK = "8ed969a4cdfe3111867ee8a0af981ef28e20acaa59a5cd821d9592b35d3a9264";
const tokenCases = [
  ["裸 token", TOK, TOK],
  ["config.json 整行", '  "token": "' + TOK + '"', TOK],
  ["整行带尾逗号", '  "token": "' + TOK + '",', TOK],
  ["整段 JSON", '{\\n  "port": 8770,\\n  "token": "' + TOK + '"\\n}', TOK],
  ["完整 URL", "http://192.168.1.1:8770/?t=" + TOK, TOK],
  ["前后空白", "  " + TOK + "  \\n", TOK],
  ["只有引号包着", '"' + TOK + '"', TOK],
  ["无冒号的 token=", "token=" + TOK, TOK],
  ["空串", "", ""],
  ["纯空白", "   ", ""],
];
let tokBad = 0;
for (const [name, input, want] of tokenCases) {
  let got;
  try {
    got = parseToken(input);
  } catch (e) {
    got = "<" + e.constructor.name + ": " + e.message + ">";
  }
  if (got !== want) {
    console.log("  FAIL  parseToken " + name + " = " + got);
    tokBad++;
  }
}
if (tokBad === 0) console.log("  ok    parseToken " + tokenCases.length + " 种粘贴形态");
failed += tokBad;

// 401 要亮出补填面板，而不是只丢一句错误话。
try {
  els.auth.hidden = true;
  askForToken("token 无效");
  if (els.auth.hidden) {
    console.log("  FAIL  401 后补填面板没出现");
    failed++;
  } else {
    console.log("  ok    401 后亮出补填面板");
  }
} catch (e) {
  console.log("  FAIL  401 后亮出补填面板: " + e.constructor.name + ": " + e.message);
  failed++;
}

// 模式来回切换：状态不该残留（封面 etag、进度条可见性等）
try {
  render({ present: true, mode: "mediakey", volume: 0.4, muted: false });
  render({ present: true, mode: "smtc", matched: true, playing: true,
           title: "a", artTag: "t1", position: 5, duration: 100, canSeek: true });
  render({ present: false });
  render({ present: true, mode: "smtc", matched: true, playing: false,
           title: "b", artTag: "t2", position: null, duration: null, canSeek: false });
  console.log("  ok    模式来回切换");
} catch (e) {
  console.log("  FAIL  模式来回切换: " + e.message);
  failed++;
}

// 换封面要放掉上一张的 blob URL。createObjectURL 建的映射不会自己消失，
// 漏掉 revoke 的话每次换歌泄漏一张图，挂一天积起来很可观。
//
// loadArt 是异步的（fetch -> blob -> Image.onload），所以这一段要等一拍。
// 导出成 promise 交给外层 await —— eval 里没法用顶层 await。
globalThis.__blobCheck = (async () => {
  const settle = () => new Promise((r) => realSetTimeout(r, 0));

  // 上面的 render() 用例自己会触发 loadArt，先让那些跑完、把计数清零，
  // 否则测的是它们的残留而不是这一段。
  globalThis.__runTimers();
  await settle();

  // 先装一张图，让 artUrl 处于「已有」状态。缺了这一步，下面第一次换图没有
  // 旧 URL 可放，revoke 的次数会少一次，期望值就跟运行顺序绑上了。
  globalThis.__etag = '"art-prime"';
  await loadArt();
  await settle();

  globalThis.__blobsCreated = 0;
  globalThis.__blobsRevoked = 0;

  for (const tag of ['"art-1"', '"art-2"', '"art-3"']) {
    globalThis.__etag = tag;
    await loadArt();
    await settle();
  }

  // 换三次图：建三个 URL，同时应当放掉三个旧的（含 prime 那张）。
  // 任何时刻只有一个 blob URL 活着。
  if (globalThis.__blobsCreated !== 3) {
    return "建立的 blob URL 数是 " + globalThis.__blobsCreated + "，期望 3";
  }
  if (globalThis.__blobsRevoked !== 3) {
    return "只释放了 " + globalThis.__blobsRevoked + " 个 blob URL，期望 3 —— 换图时漏放旧的";
  }
  return null;
})();

globalThis.__failed = failed;
`;

eval(page + suite);

let failed = globalThis.__failed;

// blob URL 的收支检查要等异步的 loadArt 跑完。
const blobProblem = await globalThis.__blobCheck;
if (blobProblem) {
  console.log("  FAIL  封面换图释放 blob URL: " + blobProblem);
  failed++;
} else {
  console.log("  ok    封面换图释放旧 blob URL");
}

// 用完整启动脚本检查两种页面。新标签页使用单独的 DOM，保留存储以模拟刷新。
function openPage(href, desktop) {
  intervals.clear();
  for (const key of Object.keys(nodes)) delete nodes[key];
  for (const key of Object.keys(winOn)) delete winOn[key];
  globalThis.__timers = [];
  document.body = el();
  if (desktop) document.body.setAttribute("data-desktop", "");
  document.getElementById("auth").hidden = true;
  location.href = href;
  history.replaceState = (_, __, path) => { location.href = new URL(path, href).href; };
  return eval(match[1] + "\n({ els, poll, loadArt })");
}

const settle = () => new Promise(resolve => realSetTimeout(resolve, 0));
const requests = [];
const state = { present: true, matched: true, mode: "smtc", title: "本机曲目",
  position: 12, duration: 90, canSeek: true, volume: 0.3 };
let reply = () => ({ ok: true, json: async () => state });
let widgetSource = "remote";
let sourceReply = (opts) => {
  if (opts.method === "POST") widgetSource = JSON.parse(opts.body).source;
  const source = widgetSource;
  return { ok: true, json: async () => ({ source }) };
};
globalThis.fetch = async (path, opts) => {
  requests.push({ path, ...opts });
  if (path === "/api/source") return sourceReply(opts);
  return reply(path);
};

const direct = openPage("http://x.test/?t=direct", false);
await settle();
assert.equal(requests.at(-1).path, "/api/state");
assert.equal(requests.at(-1).headers.Authorization, "Bearer direct");
assert.equal(direct.els.local.onclick, null);
reply = () => ({ status: 401, ok: false });
await direct.poll();
assert.equal(direct.els.auth.hidden, false);
console.log("  ok    独立网页沿用原接口和 token 补填");

let finishOld;
reply = () => new Promise(resolve => { finishOld = resolve; });
const pageUrl = "http://127.0.0.1:18770/";
const { els, poll, loadArt } = openPage(pageUrl + "#t=widget", true);
assert.equal(location.href, pageUrl);
assert.equal(requests.at(-1).path, "/api/source");
assert.equal(requests.at(-1).headers.Authorization, "Bearer widget");
await settle();
const old = requests.at(-1);
assert.equal(old.path, "/remote/api/state");
assert.equal(old.headers.Authorization, "Bearer widget");
assert.equal(localStorage.getItem("cross-next-token"), "direct");
assert.equal(els.remote.getAttribute("aria-pressed"), "true");
reply = () => ({ ok: true, json: async () => state });
await els.local.onclick();
assert.equal(widgetSource, "local");
assert.equal(requests.at(-2).path, "/api/source");
assert.equal(requests.at(-2).method, "POST");
assert.equal(requests.at(-1).path, "/local/api/state");
assert.equal(els.local.getAttribute("aria-pressed"), "true");
assert.equal(els.remote.getAttribute("aria-pressed"), "false");
assert.ok(old.signal.aborted);
finishOld({ ok: true, json: async () => ({ ...state, title: "远端旧响应" }) });
await settle();
assert.equal(els.title.textContent, state.title);
console.log("  ok    首次跟随桌面来源，切换后忽略旧响应");

els.vol.fire("input");
els.seekBar.fire("pointerdown");
els.seekBar.fire("input");
let finishBlob;
reply = () => ({ ok: true, headers: { get: () => "old" },
  blob: () => new Promise(resolve => { finishBlob = resolve; }) });
const imageLoad = loadArt();
await settle();
assert.equal(requests.at(-1).path, "/local/api/thumbnail");
reply = () => ({ ok: true, json: async () => ({ ...state, title: "远端曲目" }) });
widgetSource = "remote";
intervals.get(500)();
await settle();
assert.equal(els.remote.getAttribute("aria-pressed"), "true");
assert.equal(requests.at(-1).path, "/remote/api/state");
const count = requests.length;
els.vol.fire("change");
els.seekBar.fire("change");
globalThis.__runTimers();
finishBlob({ size: 10 });
await imageLoad;
await settle();
assert.equal(requests.length, count);
assert.ok(els.artImg.hidden);
assert.equal(els.title.textContent, "远端曲目");
await els.next.onclick();
assert.equal(requests.at(-1).path, "/remote/api/cmd");
assert.equal(requests.at(-1).body, '{"action":"next"}');
await els.mute.onclick();
assert.equal(requests.at(-1).path, "/remote/api/volume");
console.log("  ok    桌面切换后网页自动跟随，旧封面、延迟音量和拖动不会串来源");

reply = () => ({ ok: true, json: async () => ({ present: true, mode: "mediakey", volume: 0.5 }) });
await els.local.onclick();
assert.ok(els.play.disabled && els.next.disabled && els.prev.disabled);
assert.ok(!els.vol.disabled);
await els.mute.onclick();
assert.equal(requests.at(-1).path, "/local/api/volume");
const normalSource = sourceReply;
sourceReply = () => ({ ok: false, status: 503, text: async () => "请配置远端" });
await els.remote.onclick();
assert.equal(els.sourceError.textContent, "请配置远端");
assert.equal(els.local.getAttribute("aria-pressed"), "true");
assert.ok(els.play.disabled && !els.vol.disabled);
sourceReply = normalSource;
let finishCheck;
sourceReply = () => new Promise(resolve => { finishCheck = resolve; });
intervals.get(500)();
sourceReply = normalSource;
reply = () => ({ ok: true, json: async () => state });
await els.remote.onclick();
finishCheck({ ok: true, json: async () => ({ source: "local" }) });
await settle();
assert.equal(els.remote.getAttribute("aria-pressed"), "true");
assert.equal(els.sourceError.textContent, "");
console.log("  ok    切换失败保留原来源，旧查询不能覆盖新选择");

widgetSource = "local";
reply = path => path.startsWith("/remote/")
  ? { ok: false, status: 409 }
  : { ok: true, json: async () => state };
const beforeConflict = requests.length;
await els.next.onclick();
await settle();
assert.deepEqual(requests.slice(beforeConflict).map(r => r.path),
  ["/remote/api/cmd", "/api/source", "/local/api/state"]);
assert.equal(els.local.getAttribute("aria-pressed"), "true");
console.log("  ok    来源冲突时只重新同步，不重放命令");

reply = () => ({ ok: false, status: 401 });
await poll();
assert.ok(els.auth.hidden);
assert.match(els.note.textContent, /重新打开/);
sessionStorage.setItem("source", "remote");
openPage(pageUrl, true);
await settle();
assert.equal(requests.at(-1).path, "/local/api/state");
assert.equal(requests.at(-1).headers.Authorization, "Bearer widget");
console.log("  ok    本地无媒体会话只调音量，远端报错、凭据过期和刷新处理正确");

console.log(failed ? `\n${failed} 个失败` : "\n全部通过");
process.exit(failed ? 1 : 0);
