import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { PhysicalSize } from "@tauri-apps/api/dpi";
import { open, save } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import "./styles.css";

/** 浏览器预览环境没有 Tauri 运行时：窗口控制 / 文件选择 / 拖拽等仅在真实 app 内启用 */
const hasTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

/** 窗口固定宽度（与 tauri.conf.json 的 width/minWidth 保持一致） */
const WIN_W = 960;

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;

/** HTML 转义：文件名 / 许可字段等外部数据拼进 innerHTML 前必须先过这一层 */
function escapeHtml(s: string): string {
  return s.replace(/[&<>"']/g, (c) =>
    c === "&" ? "&amp;" : c === "<" ? "&lt;" : c === ">" ? "&gt;" : c === '"' ? "&quot;" : "&#39;",
  );
}

/* ===== 后端接口类型 ===== */
interface ImageInfo {
  name: string;
  size: number;
  width: number;
  height: number;
  /** 预览用缩略图（PNG base64，不含 data URL 前缀） */
  preview: string;
}
interface CutResult {
  /** 抠图结果预览（透明 PNG base64） */
  preview: string;
  elapsed_ms: number;
}
interface LicenseItem { n: string; a: string; l: string; u: string }
interface LicenseText { id: string; title: string; text: string; }
interface AppInfo {
  name: string;
  version: string;
  copyright: string;
  homepage: string;
  licenses: LicenseItem[];
}

type Kind = "png" | "mask";

/* ===== 运行状态 ===== */
let curPath: string | null = null;
let busy = false;
/** 导出进行中标志：导出要按原图全分辨率重跑推理 + 编码，缓存未命中可达 8 秒以上，
 *  期间不禁按钮会连续弹出多个保存对话框并并发写同一文件 */
let exporting = false;
/** 最近一次抠图结果（未精修的原生 RGBA），滑块精修都基于它实时运算，避免重复推理 */
let curRGBA: ImageData | null = null;

const IMG_EXT = ["jpg", "jpeg", "png", "webp", "bmp"];

/* ===== Message（替换 alert） ===== */
const MSG_ICONS: Record<string, string> = {
  success: '<svg viewBox="0 0 24 24"><path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/><polyline points="22 4 12 14.01 9 11.01"/></svg>',
  info: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>',
  error: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="10"/><line x1="15" y1="9" x2="9" y2="15"/><line x1="9" y1="9" x2="15" y2="15"/></svg>',
};

function showMsg(type: "success" | "info" | "error", text: string): void {
  const root = $("msgRoot");
  const el = document.createElement("div");
  el.className = `msg msg-${type}`;
  el.innerHTML = MSG_ICONS[type] || MSG_ICONS.info;
  const copy = document.createElement("span");
  copy.className = "msg-copy";
  copy.textContent = text;
  el.appendChild(copy);
  root.appendChild(el);
  requestAnimationFrame(() => el.classList.add("show"));
  setTimeout(() => {
    el.classList.remove("show");
    setTimeout(() => el.remove(), 300);
  }, 3000);
}

/* ===== 主题 ===== */
function applyTheme(dark: boolean): void {
  document.documentElement.setAttribute("data-theme", dark ? "dark" : "light");
  $("tbMoon").classList.toggle("hidden", !dark);
  $("tbSun").classList.toggle("hidden", dark);
  localStorage.setItem("theme", dark ? "dark" : "light");
  // 窗口底色跟随主题：fitWindow setSize 瞬间露出的底色不闪黑/白。
  // 必须用 8 位不透明 hex（6 位在部分 Tauri 版本会被解析为透明 → 黑闪）。
  if (hasTauri) {
    getCurrentWindow()
      .setBackgroundColor(dark ? "#17171AFF" : "#FFFFFFFF")
      .catch(() => {});
  }
}

function initTheme(): void {
  const saved = localStorage.getItem("theme");
  const dark = saved ? saved === "dark" : window.matchMedia("(prefers-color-scheme: dark)").matches;
  applyTheme(dark);
  $("btn-theme").addEventListener("click", () => {
    applyTheme(document.documentElement.getAttribute("data-theme") !== "dark");
  });
}

/* ===== 窗口尺寸（防抖；高度变化后保持屏幕居中，用户拖动过则不再强制） ===== */
let fitPending = false;

function requestFitWindow(): void {
  if (!hasTauri || fitPending) return;
  fitPending = true;
  setTimeout(() => {
    fitPending = false;
    void fitWindow();
  }, 120);
}

// 窗口固定 700px（.win 由 CSS 定高 min(700px,100dvh)，拖入区/预览区弹性撑满，无留白）

async function fitWindow(): Promise<void> {
  try {
    const win = getCurrentWindow();
    const scale = await win.scaleFactor();
    const fixedWidth = Math.round(WIN_W * scale);
    // 窗口固定 700px（.win 由 CSS 定高 min(700px,100dvh)，拖入区/预览区弹性撑满，无留白）
    const targetH = 700;
    const targetPhysical = Math.round(targetH * scale);
    const cur = await win.outerSize();
    const dark = document.documentElement.getAttribute("data-theme") === "dark";
    await win.setBackgroundColor(dark ? "#17171AFF" : "#FFFFFFFF").catch(() => {});
    if (cur.height !== targetPhysical) {
      await win.setSize(new PhysicalSize(fixedWidth, targetPhysical));
    }
    // 居中由 tauri.conf.json 的 "center": true 负责，此处不再 setPosition
  } catch {
    /* 非 Tauri 环境忽略 */
  }
}

/* ===== 滑块对比 + 缩放查看 ===== */
/** 供外部（新图载入）复位滑块与缩放，initViewer 内部赋值 */
let resetCompareFn: (() => void) | null = null;

function initViewer(): void {
  const cmp = $("cmp");
  const fg = $("cmpFg");
  const handle = $("cmpHandle");
  const state = { scale: 1, tx: 0, ty: 0 };
  let mode: "slider" | "pan" | null = null;
  let panStart: { x: number; y: number; tx: number; ty: number } | null = null;

  const imgs = () => [$("img-src") as HTMLImageElement, $("img-out") as HTMLImageElement];

  function moveTo(clientX: number): void {
    const r = cmp.getBoundingClientRect();
    let pct = ((clientX - r.left) / r.width) * 100;
    pct = Math.max(3, Math.min(97, pct));
    handle.style.left = `${pct}%`;
    handle.setAttribute("aria-valuenow", String(Math.round(pct)));
    fg.style.clipPath = `inset(0 0 0 ${pct}%)`;
  }

  function applyTransform(): void {
    const t = `translate(${state.tx}px, ${state.ty}px) scale(${state.scale})`;
    imgs().forEach((im) => {
      im.style.transform = t;
    });
    cmp.classList.toggle("zoomed", state.scale > 1);
    $("pureZoom").textContent = `${Math.round(state.scale * 100)}%`;
  }

  function resetCompare(): void {
    state.scale = 1;
    state.tx = 0;
    state.ty = 0;
    applyTransform();
    const r = cmp.getBoundingClientRect();
    moveTo(r.left + r.width / 2);
  }
  resetCompareFn = resetCompare;

  cmp.addEventListener(
    "wheel",
    (e: WheelEvent) => {
      // 仅完成态可缩放：pending（原图已显示、抠图未完成）时右侧无图，
      // 缩放会残留变换到下一条结果上
      if (cmp.dataset.state !== "done") return;
      e.preventDefault();
      const ns = state.scale * (e.deltaY < 0 ? 1.15 : 0.87);
      state.scale = Math.max(1, Math.min(5, ns));
      if (state.scale === 1) {
        state.tx = 0;
        state.ty = 0;
      }
      applyTransform();
    },
    { passive: false }
  );

  cmp.addEventListener("pointerdown", (e: PointerEvent) => {
    if (cmp.dataset.state === "busy") return;
    if (cmp.dataset.state !== "done") return;
    const r = cmp.getBoundingClientRect();
    const hr = handle.getBoundingClientRect();
    const handleX = hr.left + hr.width / 2 - r.left;
    if (Math.abs(e.clientX - r.left - handleX) < 26) {
      mode = "slider";
    } else if (state.scale > 1) {
      mode = "pan";
      panStart = { x: e.clientX, y: e.clientY, tx: state.tx, ty: state.ty };
    } else {
      mode = "slider";
    }
    cmp.setPointerCapture(e.pointerId);
    if (mode === "slider") moveTo(e.clientX);
    else cmp.classList.add("dragging");
  });

  cmp.addEventListener("pointermove", (e: PointerEvent) => {
    if (mode === "slider") moveTo(e.clientX);
    else if (mode === "pan" && panStart) {
      state.tx = panStart.tx + (e.clientX - panStart.x);
      state.ty = panStart.ty + (e.clientY - panStart.y);
      // 平移边界钳制：把偏移限制在「图片缩放后半径」内，图片中心始终留在
      // 可视区内 —— 此前无钳制，放大后图片可以被整个拖出画面找不回来
      const im = imgs()[0];
      if (im && im.offsetWidth > 0) {
        const maxX = (im.offsetWidth * state.scale) / 2;
        const maxY = (im.offsetHeight * state.scale) / 2;
        state.tx = Math.min(maxX, Math.max(-maxX, state.tx));
        state.ty = Math.min(maxY, Math.max(-maxY, state.ty));
      }
      applyTransform();
    }
  });

  const endDrag = (): void => {
    mode = null;
    cmp.classList.remove("dragging");
  };
  cmp.addEventListener("pointerup", endDrag);
  cmp.addEventListener("pointercancel", endDrag);
  cmp.addEventListener("dblclick", resetCompare);

  // 键盘无障碍：←→ 微调 ±2，Home/End 到两端。
  // 指针拖动 clamp 到 3~97 是防误触的视觉约束；键盘应能真正到达 0/100，
  // 否则与 role=slider 声明的 0-100 值域矛盾（aria-valuenow 永远到不了边界）
  handle.addEventListener("keydown", (e: KeyboardEvent) => {
    if (cmp.dataset.state !== "done") return;
    let n = parseInt(handle.getAttribute("aria-valuenow") ?? "50", 10);
    let atEnd = false;
    if (e.key === "ArrowLeft") n -= 2;
    else if (e.key === "ArrowRight") n += 2;
    else if (e.key === "Home") { n = 0; atEnd = true; }
    else if (e.key === "End") { n = 100; atEnd = true; }
    else return;
    e.preventDefault();
    n = Math.max(0, Math.min(100, n));
    if (atEnd) {
      handle.style.left = `${n}%`;
      handle.setAttribute("aria-valuenow", String(n));
      fg.style.clipPath = `inset(0 0 0 ${n}%)`;
    } else {
      const r = cmp.getBoundingClientRect();
      moveTo(r.left + (r.width * n) / 100);
    }
  });
}

/* ===== 载入与抠图 ===== */
function fmtSize(bytes: number): string {
  if (bytes >= 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(2)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
}

function setCmpState(s: "pending" | "busy" | "done"): void {
  $("cmp").dataset.state = s;
  // 状态切换会改变内容高度（拖入区 ↔ 对比区），统一在此处触发窗口贴合，
  // 避免每个调用点各自记得调 requestFitWindow 而遗漏。
  requestFitWindow();
}

function setExportEnabled(on: boolean): void {
  ($("btn-mask") as HTMLButtonElement).disabled = !on;
  ($("btn-export") as HTMLButtonElement).disabled = !on;
}

/** 载入令牌：连续拖入多图时只有最后一次的结果允许写状态。
 *  busy 只覆盖 runCut（抠图）阶段，load_image 的 await 窗口内 busy 仍为 false，
 *  两个 loadFile 会同时在飞；若无令牌，后返回的旧请求会覆盖 curPath，
 *  造成「左侧显示 A 的原图、右侧却是 B 的抠图结果」，而导出又按 B 全图重跑。 */
let loadToken = 0;

async function loadFile(path: string): Promise<void> {
  if (busy || exporting) return;
  const my = ++loadToken;
  // 先作废旧图缓存：抠图失败时 curRGBA 若残留上一张图的像素，
  // 精修滑块一动就会把旧图结果画进 img-out，与新图叠成错图
  const prevRGBA = curRGBA;
  curRGBA = null;
  try {
    const info = await invoke<ImageInfo>("load_image", { path });
    if (my !== loadToken) return; // 已有更新的载入请求，丢弃本次过期结果
    curPath = path;
    ($("img-src") as HTMLImageElement).src = `data:image/png;base64,${info.preview}`;
    ($("img-out") as HTMLImageElement).removeAttribute("src");
    $("file-meta").innerHTML =
      `<b>${escapeHtml(info.name)}</b> · <span class="num">${fmtSize(info.size)}</span> · <span class="num">${info.width}×${info.height}</span>`;
    $("dz").classList.add("hidden");
    $("work").classList.remove("hidden");
    setCmpState("pending");
    setExportEnabled(false);
    // 新图载入：精修滑块复位（否则上一张的羽化/阈值/去彩边被静默套用，
    // 与 resetAll 的既定意图一致）、clip-path 复位、缩放回 100%
    resetRefineControls();
    void runCut();
  } catch (e) {
    if (my !== loadToken) return; // 过期请求的报错不打扰用户
    // 恢复上一张图的 RGBA：坏图载入失败后界面仍是上一张的完成态，
    // 但 curRGBA 若维持 null，applyRefine 会永久早退 —— 滑块无反应、数值冻结且无提示
    curRGBA = prevRGBA;
    showMsg("error", `无法打开图片：${String(e)}`);
  }
}

/** 抠图：结果预览（缩略图）用于对比；导出时由后端按原图全分辨率重新处理 */
async function runCut(): Promise<void> {
  if (!curPath || busy) return;
  busy = true;
  setCmpState("busy");
  setExportEnabled(false);
  $("result-note").textContent = "正在抠图…";
  let res: CutResult;
  try {
    res = await invoke<CutResult>("cut_image", { path: curPath });
  } catch (e) {
    setCmpState("pending");
    $("result-note").textContent = "抠图失败，请重试";
    // 必须清掉上一张的结果：否则左侧还是「尚未载入图片」的占位、
    // 右侧却露出半边旧图，看起来像界面错乱
    ($("img-out") as HTMLImageElement).removeAttribute("src");
    showMsg("error", `抠图失败：${String(e)}`);
    busy = false;
    return;
  }
  // 缓存原生抠图结果（未精修），后续滑块精修都基于它，无需重跑模型。
  // 与推理分开 try：预览图解码失败时推理其实已成功且后端已缓存，
  // 报「抠图失败」是误导（重试也只需重新拿预览，不会重跑模型）
  try {
    curRGBA = await loadImageData(`data:image/png;base64,${res.preview}`);
  } catch (e) {
    curRGBA = null;
    setCmpState("pending");
    $("result-note").textContent = "预览图解码失败，请重试";
    ($("img-out") as HTMLImageElement).removeAttribute("src");
    showMsg("error", `抠图已完成，但预览图解码失败（${String(e)}），请重试`);
    busy = false;
    return;
  }
  setCmpState("done");
  await applyRefine();
  // 耗时数字用 .num 等宽，连续处理多张时数字不会左右跳动
  $("result-note").innerHTML =
    `已处理 · 用时 <span class="num">${(res.elapsed_ms / 1000).toFixed(1)}</span>s`;
  setExportEnabled(true);
  busy = false;
}

/** 复位精修控件与缩放/滑块（resetAll 与演示载入共用，避免漏复位串味） */
function resetRefineControls(): void {
  ($("rng-feather") as HTMLInputElement).value = "0";
  ($("rng-threshold") as HTMLInputElement).value = "50";
  ($("chk-defringe") as HTMLInputElement).checked = false;
  resetCompareFn?.();
}

function resetAll(): void {
  // 关键：自增 loadToken 作废仍在途的 load_image。否则大图还在解码 / 传 base64 时
  // 点「重选」，清空后旧请求返回又会写回 curPath、显示图片并自动开始抠图 ——
  // 界面短暂清空后自己又回来了，看起来像重选按钮失灵。
  loadToken++;
  // 取消待触发的精修：它闭包里引用的是刚被清空的 curRGBA
  if (refineTimer !== null) {
    clearTimeout(refineTimer);
    refineTimer = null;
  }
  curPath = null;
  curRGBA = null;
  // 复位精修控件：否则上一张图的羽化 / 阈值 / 去彩边会被静默套用到下一张
  resetRefineControls();
  ($("img-src") as HTMLImageElement).removeAttribute("src");
  ($("img-out") as HTMLImageElement).removeAttribute("src");
  $("file-meta").textContent = "—";
  $("result-note").textContent = "等待处理";
  setExportEnabled(false);
  setCmpState("pending");
  $("work").classList.add("hidden");
  $("dz").classList.remove("hidden");
  requestFitWindow();
}

/* ===== 边缘精修（前端实时预览版，仅对已完成抠图的 RGBA 做后处理） ===== */
function loadImageData(src: string): Promise<ImageData> {
  return new Promise((resolve, reject) => {
    const img = new Image();
    img.onload = () => {
      const c = document.createElement("canvas");
      c.width = img.width;
      c.height = img.height;
      const ctx = c.getContext("2d")!;
      ctx.drawImage(img, 0, 0);
      resolve(ctx.getImageData(0, 0, img.width, img.height));
    };
    img.onerror = () => reject(new Error("预览图解码失败"));
    img.src = src;
  });
}

/** 对原生抠图 RGBA 应用羽化 / 阈值 / 去彩边，返回精修后 ImageData */
function refineImage(
  src: ImageData,
  feather: number,
  threshold: number,
  defringe: number,
): ImageData {
  const { width: w, height: h } = src;
  const out = new ImageData(w, h);
  out.data.set(src.data);

  // 1) 边缘阈值：以 50% 为中性，向上推硬（保留更多前景），向下推软
  if (threshold !== 50) {
    const t = threshold / 100;
    const lo = Math.max(0, t - 0.15);
    const hi = Math.min(1, t + 0.15);
    for (let i = 0; i < out.data.length; i += 4) {
      const a = out.data[i + 3] / 255;
      const na = hi > lo ? (a - lo) / (hi - lo) : a;
      out.data[i + 3] = Math.max(0, Math.min(1, na)) * 255;
    }
  }

  // 2) 羽化：仅对 alpha 通道做高斯模糊（ctx.filter 模糊整图会连带 RGB，故拆通道处理）
  if (feather > 0) {
    const aCanvas = document.createElement("canvas");
    aCanvas.width = w;
    aCanvas.height = h;
    const actx = aCanvas.getContext("2d")!;
    const aImg = actx.createImageData(w, h);
    for (let i = 0; i < out.data.length; i += 4) {
      aImg.data[i] = aImg.data[i + 1] = aImg.data[i + 2] = out.data[i + 3];
      aImg.data[i + 3] = 255;
    }
    actx.putImageData(aImg, 0, 0);
    const bCanvas = document.createElement("canvas");
    bCanvas.width = w;
    bCanvas.height = h;
    const bctx = bCanvas.getContext("2d")!;
    // 量纲与后端 refine 对齐：r = (feather/20)*0.04*短边，CSS blur(r) 等效高斯 sigma=r/2
    const r = (feather / 20) * 0.04 * Math.min(w, h);
    bctx.filter = `blur(${r}px)`;
    bctx.drawImage(aCanvas, 0, 0);
    bctx.filter = "none";
    const bImg = bctx.getImageData(0, 0, w, h);
    for (let i = 0; i < out.data.length; i += 4) out.data[i + 3] = bImg.data[i];
  }

  // 3) 去彩边：半透明边缘像素常混入背景色，把它往「内侧更实的前景色」拉
  if (defringe > 0) {
    const snap = new Uint8ClampedArray(out.data);
    for (let y = 0; y < h; y++) {
      for (let x = 0; x < w; x++) {
        const idx = (y * w + x) * 4;
        const alpha = out.data[idx + 3];
        if (alpha > 0 && alpha < 255) {
          let bestA = -1;
          let bi = idx;
          for (let dy = -1; dy <= 1; dy++) {
            for (let dx = -1; dx <= 1; dx++) {
              const nx = x + dx;
              const ny = y + dy;
              if (nx < 0 || ny < 0 || nx >= w || ny >= h) continue;
              const na = out.data[(ny * w + nx) * 4 + 3];
              if (na > bestA) {
                bestA = na;
                bi = (ny * w + nx) * 4;
              }
            }
          }
          if (bestA > alpha) {
            const k = defringe;
            out.data[idx] = out.data[idx] + (snap[bi] - out.data[idx]) * k;
            out.data[idx + 1] = out.data[idx + 1] + (snap[bi + 1] - out.data[idx + 1]) * k;
            out.data[idx + 2] = out.data[idx + 2] + (snap[bi + 2] - out.data[idx + 2]) * k;
          }
        }
      }
    }
  }

  return out;
}

let refineTimer: number | null = null;
async function applyRefine(): Promise<void> {
  if (!curRGBA) return;
  const feather = parseInt((document.getElementById("rng-feather") as HTMLInputElement).value, 10);
  const threshold = parseInt((document.getElementById("rng-threshold") as HTMLInputElement).value, 10);
  const defringe = (document.getElementById("chk-defringe") as HTMLInputElement).checked ? 1 : 0;
  $("val-feather").textContent = `${feather}px`;
  $("val-threshold").textContent = `${threshold}%`;
  const out = refineImage(curRGBA, feather, threshold, defringe);
  const c = document.createElement("canvas");
  c.width = out.width;
  c.height = out.height;
  c.getContext("2d")!.putImageData(out, 0, 0);
  ($("img-out") as HTMLImageElement).src = c.toDataURL("image/png");
}

/* ===== 导出（后端按原图全分辨率处理并落盘） ===== */
async function exportAs(kind: Kind): Promise<void> {
  if (!curPath) {
    // 演示模式下 curPath 恒为 null 但导出按钮却是启用的，此前点了完全没反应
    showMsg("info", hasTauri ? "请先载入图片" : "演示模式无法导出到文件（真实 app 内启用）");
    return;
  }
  if (exporting) {
    showMsg("info", "上一次导出尚未完成，请稍候");
    return;
  }
  exporting = true;
  setExportEnabled(false);
  try {
    let out: string | null = null;
    if (hasTauri) {
      const base = curPath.replace(/\.[^.\\/]+$/, "");
      out = await save({
        defaultPath: kind === "mask" ? `${base}_mask.png` : `${base}_nobg.png`,
        filters: [{ name: "PNG 图片", extensions: ["png"] }],
      });
    }
    if (!out) return;
    // 原生保存对话框允许手动键入 foo.jpg 绕过 filters。而 image 的 JPEG 编码器
    // 接受 RGBA 却只取 RGB（不报错），于是用户拿到一张没有透明度的图，界面却提示
    // 「透明 PNG 已导出」—— 静默错误产物比报错更糟，必须在这里拦下。
    // 蒙版同理：灰度蒙版存 JPG/WebP 是有损压缩，边缘灰阶会被破坏。
    if (!/\.png$/i.test(out)) {
      showMsg("error",
        kind === "mask"
          ? "蒙版必须导出为 PNG（JPG/WebP 是有损压缩，会破坏蒙版灰阶），请把文件名后缀改为 .png"
          : "透明底必须导出为 PNG（JPEG 不支持透明通道），请把文件名后缀改为 .png");
      return;
    }
    const feather = parseInt((document.getElementById("rng-feather") as HTMLInputElement).value, 10);
    const threshold = parseInt((document.getElementById("rng-threshold") as HTMLInputElement).value, 10);
    const defringe = (document.getElementById("chk-defringe") as HTMLInputElement).checked;
    await invoke<string>("export_result", { path: curPath, outPath: out, kind, feather, threshold, defringe });
    showMsg("success", kind === "mask" ? "蒙版已导出" : "透明 PNG 已导出");
  } catch (e) {
    showMsg("error", `导出失败：${String(e)}`);
  } finally {
    // 取消保存对话框 / 后缀不合规等 return 分支也会走到这里，标志不会被永久占用。
    // 必须确认没有新的抠图在跑才重新点亮按钮：否则导出收尾与新一轮 runCut 竞争，
    // 抠图进行中按钮提前可用，导出/精修状态会错乱
    exporting = false;
    if (curPath && !busy) setExportEnabled(true);
  }
}

/* ===== 浏览器演示专用：用亮度粗略生成蒙版（仅预览精修效果，非真实抠图） ===== */
function demoCut(src: ImageData): ImageData {
  const out = new ImageData(src.width, src.height);
  for (let i = 0; i < src.data.length; i += 4) {
    const lum = (0.299 * src.data[i] + 0.587 * src.data[i + 1] + 0.114 * src.data[i + 2]) / 255;
    const a = Math.max(0, Math.min(1, (0.78 - lum) / 0.35));
    out.data[i] = src.data[i];
    out.data[i + 1] = src.data[i + 1];
    out.data[i + 2] = src.data[i + 2];
    out.data[i + 3] = a * 255;
  }
  return out;
}

/* 浏览器演示：自动载入内置示例图，让边缘精修面板立即可见、可拖（非真实引擎） */
function loadDemoSample(): void {
  const w = 460, h = 340;
  const c = document.createElement("canvas");
  c.width = w; c.height = h;
  const ctx = c.getContext("2d")!;
  const bg = ctx.createLinearGradient(0, 0, w, h);
  bg.addColorStop(0, "#bcd4ff");
  bg.addColorStop(1, "#eaf2ff");
  ctx.fillStyle = bg; ctx.fillRect(0, 0, w, h);
  const cx = w * 0.44, cy = h * 0.5, r = 118;
  const g = ctx.createRadialGradient(cx, cy, 10, cx, cy, r);
  g.addColorStop(0, "#ff5a5a");
  g.addColorStop(0.75, "#e23b3b");
  g.addColorStop(1, "#c92f2f");
  ctx.fillStyle = g;
  ctx.beginPath(); ctx.arc(cx, cy, r, 0, Math.PI * 2); ctx.fill();
  ctx.globalAlpha = 0.55;
  ctx.fillStyle = "#39b54a";
  ctx.beginPath(); ctx.ellipse(w * 0.72, h * 0.68, 56, 28, -0.5, 0, Math.PI * 2); ctx.fill();
  ctx.globalAlpha = 1;
  const src = ctx.getImageData(0, 0, w, h);
  applyDemoResult(c.toDataURL("image/png"), demoCut(src), "示例图 · 仅供预览", "已载入示例图：可直接拖动「羽化 / 边缘阈值 / 去彩边」看实时效果");
}

/** 演示模式共用的「载入完成」收尾（内置示例图与本地图片两条路径此前完全重复）：
 *  统一复位精修控件/滑块/缩放与 file-meta，避免某条路径漏复位串味 */
function applyDemoResult(srcSrc: string, demo: ImageData, meta: string, message: string): void {
  ($("img-src") as HTMLImageElement).src = srcSrc;
  ($("dz") as HTMLElement).classList.add("hidden");
  ($("work") as HTMLElement).classList.remove("hidden");
  resetRefineControls();
  setCmpState("done");
  setExportEnabled(true);
  curRGBA = demo;
  void applyRefine();
  // file-meta 与真实载入路径（loadFile）同用 innerHTML；meta 由调用方负责转义
  ($("file-meta") as HTMLElement).innerHTML = meta;
  showMsg("info", message);
}

/* ===== 版权弹窗 ===== */
async function initAbout(): Promise<void> {
  const modal = $("aboutModal");
  const close = () => modal.classList.remove("show");
  $("btn-about").addEventListener("click", () => {
    modal.classList.add("show");
    void loadAppInfo();
  });
  modal.querySelectorAll("[data-close]").forEach((el) => el.addEventListener("click", close));
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") close();
  });
  // 所有外链（官网 + 开源致谢）统一经 opener 插件在系统默认浏览器打开：
  // WebView 内 target=_blank 会被拦截，动态渲染的 .lic-link 也必须走这里
  document.addEventListener("click", (e) => {
    const a = (e.target as Element).closest?.("a[href^='http']") as HTMLAnchorElement | null;
    if (!a) return;
    e.preventDefault();
    if (hasTauri) void openUrl(a.href);
    else window.open(a.href, "_blank");
  });
}

async function loadAppInfo(): Promise<void> {
  const list = $("licList");
  const render = (items: LicenseItem[]): void => {
    list.innerHTML = "";
    items.forEach((t) => {
      const li = document.createElement("li");
      li.innerHTML =
        `<span class="li-main"><a class="lic-link" href="${escapeHtml(t.u)}" target="_blank" rel="noopener" title="在 GitHub 打开">${escapeHtml(t.n)}</a>` +
        `<i>${escapeHtml(t.a)}</i></span><span class="lic">${escapeHtml(t.l)}</span>`;
      list.appendChild(li);
    });
  };
  if (!hasTauri) {
    // 浏览器演示模式：使用内置清单（与真机 get_app_info 同源），无离线许可证全文
    render(DEMO_LICENSES);
    $("licTexts").closest(".about-license-texts")?.setAttribute("hidden", "");
    return;
  }
  try {
    const info = await invoke<AppInfo>("get_app_info");
    $("ab-name").textContent = info.name;
    $("ab-ver").textContent = info.version;
    $("ab-copy").textContent = info.copyright;
    ($("ab-site") as HTMLAnchorElement).href = info.homepage;
    render(info.licenses);
  } catch {
    /* 忽略：非 Tauri 环境 */
  }
  // 许可证全文：编译期嵌入 exe，离线可读
  invoke<LicenseText[]>("get_license_texts")
    .then((items) => {
      const box = $("licTexts");
      box.innerHTML = "";
      items.forEach((t) => {
        const d = document.createElement("details");
        const sum = document.createElement("summary");
        sum.textContent = `${t.id} · ${t.title}`;
        const pre = document.createElement("pre");
        pre.textContent = t.text;
        d.append(sum, pre);
        box.appendChild(d);
      });
    })
    .catch((e) => console.error("读取许可证全文失败:", e));
}

// 与后端 licenses() 同源，供浏览器演示模式展示
const DEMO_LICENSES: LicenseItem[] = [
  { n: "Tauri", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/tauri" },
  { n: "tauri-plugin-dialog", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/plugins-workspace" },
  { n: "tauri-plugin-opener", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/plugins-workspace" },
  { n: "serde", a: "David Tolnay", l: "MIT OR Apache-2.0", u: "https://github.com/serde-rs/serde" },
  { n: "indexmap", a: "indexmap contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/indexmap-rs/indexmap" },
  { n: "base64", a: "Marshall Pierce", l: "MIT OR Apache-2.0", u: "https://github.com/marshallpierce/rust-base64" },
  { n: "image", a: "The image-rs Developers", l: "MIT OR Apache-2.0", u: "https://github.com/image-rs/image" },
  { n: "ort", a: "pyke.io, Nicolas Bigaouette", l: "MIT OR Apache-2.0", u: "https://github.com/pykeio/ort" },
  { n: "ndarray", a: "Ulrik Sverdrup, Jim Turner", l: "MIT OR Apache-2.0", u: "https://github.com/rust-ndarray/ndarray" },
  { n: "once_cell", a: "Aleksey Kladov", l: "MIT OR Apache-2.0", u: "https://github.com/matklad/once_cell" },
  { n: "BiRefNet", a: "ZhengPeng", l: "MIT", u: "https://github.com/ZhengPeng7/BiRefNet" },
  { n: "ONNX Runtime", a: "Microsoft Corporation", l: "MIT", u: "https://github.com/microsoft/onnxruntime" },
  { n: "@tauri-apps/api", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/tauri" },
  { n: "@tauri-apps/plugin-dialog", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/plugins-workspace" },
  { n: "@tauri-apps/plugin-opener", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/plugins-workspace" },
  { n: "Inter", a: "The Inter Project Authors", l: "OFL-1.1", u: "https://github.com/rsms/inter" },
  { n: "Source Han Sans", a: "Adobe", l: "OFL-1.1", u: "https://github.com/adobe-fonts/source-han-sans" },
];

/* ===== 初始化 ===== */
function init(): void {
  initTheme();
  initViewer();
  void initAbout();

  // 窗口按钮
  if (hasTauri) {
    const win = getCurrentWindow();
    $("btn-min").addEventListener("click", () => void win.minimize());
    $("btn-close").addEventListener("click", () => void win.close());
    // 用户手动拖动过窗口后不再强制居中

  } else {
    document.body.classList.add("demo");
    $("btn-min").addEventListener("click", () => showMsg("info", "演示：最小化"));
    $("btn-close").addEventListener("click", () => showMsg("info", "演示：关闭"));
    // 浏览器演示：用本地图片做示例抠图，便于预览边缘精修效果（非真实引擎）
    const fileInput = $("fileInput") as HTMLInputElement;
    $("btn-open").addEventListener("click", () => fileInput.click());
    fileInput.addEventListener("change", () => {
      const f = fileInput.files?.[0];
      if (!f) return;
      const reader = new FileReader();
      reader.onload = () => {
        const url = reader.result as string;
        const img = new Image();
        img.onload = () => {
          const c = document.createElement("canvas");
          c.width = img.width;
          c.height = img.height;
          const ctx = c.getContext("2d")!;
          ctx.drawImage(img, 0, 0);
          const src = ctx.getImageData(0, 0, img.width, img.height);
          applyDemoResult(
            url,
            demoCut(src),
            `<b>${escapeHtml(f.name)}</b> · 演示模式`,
            "演示模式：已用亮度生成示例蒙版，仅供预览边缘精修",
          );
        };
        img.src = url;
      };
      reader.readAsDataURL(f);
      fileInput.value = "";
    });
    // 演示模式：页面加载即自动载入示例图，让边缘精修面板立即可见
    loadDemoSample();
  }

  // 打开文件 / 重选。演示模式已在上面的 else 分支为 btn-open 注册过 fileInput.click()，
  // 这里若再注册一次，点一下会同时弹出系统文件框和「真实 app 内启用」的自相矛盾提示
  if (hasTauri) {
    $("btn-open").addEventListener("click", async () => {
      if (busy || exporting) {
        showMsg("info", busy ? "正在抠图，请稍候…" : "正在导出，请稍候…");
        return;
      }
      const picked = await open({ multiple: false, filters: [{ name: "图片", extensions: IMG_EXT }] });
      const p = Array.isArray(picked) ? picked[0] : picked;
      if (p) void loadFile(p as string);
    });
  }

  $("btn-reset").addEventListener("click", () => {
    // 忙时必须有反馈，且导出在途（busy=false 的 8 秒窗口）同样禁止清空：
    // 否则界面被清空后，在途导出完成还会在空态上弹「已导出」
    if (busy) {
      showMsg("info", "正在抠图，请稍候…");
      return;
    }
    if (exporting) {
      showMsg("info", "正在导出，请稍候…");
      return;
    }
    resetAll();
  });

  $("dz").addEventListener("click", () => $("btn-open").click());
  // 键盘可达：拖入区可 Tab 聚焦，Enter/Space 等效点击（role=button 语义）
  $("dz").addEventListener("keydown", (e) => {
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      $("btn-open").click();
    }
  });

  $("btn-export").addEventListener("click", () => void exportAs("png"));
  $("btn-mask").addEventListener("click", () => void exportAs("mask"));

  // 边缘精修：滑块/开关实时预览（前端 canvas，不重推理）
  const onRefine = (): void => {
    if (refineTimer !== null) clearTimeout(refineTimer);
    refineTimer = window.setTimeout(() => void applyRefine(), 24);
  };
  ($("rng-feather") as HTMLInputElement).addEventListener("input", onRefine);
  ($("rng-threshold") as HTMLInputElement).addEventListener("input", onRefine);
  ($("chk-defringe") as HTMLInputElement).addEventListener("change", onRefine);

  // 拖放
  if (hasTauri) {
    void getCurrentWebview().onDragDropEvent((event) => {
      if (event.payload.type === "over") {
        $("dz").classList.add("over");
      } else if (event.payload.type === "drop") {
        $("dz").classList.remove("over");
        // 与「打开图片」入口一致：忙时忽略，但必须提示，否则用户以为拖放坏了。
        // 导出在途（busy=false 的窗口期）同样要拦，避免与在途导出并发
        if (busy || exporting) {
          showMsg("info", busy ? "正在抠图，请稍候…" : "正在导出，请稍候…");
          return;
        }
        const paths = event.payload.paths;
        const hits = paths.filter((p) => IMG_EXT.includes(p.split(".").pop()?.toLowerCase() ?? ""));
        if (hits.length > 1) showMsg("info", `一次只能处理一张，仅处理第一张：${hits[0].split(/[\\/]/).pop()}`);
        if (hits.length > 0) void loadFile(hits[0]);
        else showMsg("error", "请拖入图片文件（JPG / PNG / WebP / BMP）");
      } else {
        $("dz").classList.remove("over");
      }
    });
  }

  requestFitWindow();
  window.addEventListener("resize", requestFitWindow);
}

init();

/* ===== 原生软件感：禁右键菜单（输入框保留，便于粘贴） ===== */
document.addEventListener("contextmenu", (e) => {
  const t = e.target;
  if (t instanceof HTMLElement && t.closest("input, textarea, [contenteditable]")) return;
  e.preventDefault();
});
