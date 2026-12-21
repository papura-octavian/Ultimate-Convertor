import { t, lang, setLang, applyStatic } from "./i18n.js";
import { icon, hydrateIcons } from "./icons.js";
import { initTools, refreshTools } from "./tools.js";

// Outside the app (a plain browser) a tiny fake backend keeps the UI usable for design work.
const tauri = window.__TAURI__ ?? (await import("./dev-mock.js")).default;
const { invoke } = tauri.core;
const { listen } = tauri.event;
const appWindow = tauri.window.getCurrentWindow();

const $ = (sel) => document.querySelector(sel);
const KINDS = ["image", "video", "audio", "data", "document"];
const FORMAT_CLOUD = {
  image: ["HEIC", "AVIF", "WEBP", "PNG", "JPG", "GIF", "TIFF", "BMP", "ICO", "TGA", "QOI", "EXR", "HDR", "PDF"],
  video: ["MP4", "MKV", "MOV", "WEBM", "AVI", "WMV", "FLV", "MTS", "3GP"],
  audio: ["MP3", "WAV", "FLAC", "M4A", "OGG", "OPUS", "WMA", "AIFF"],
  data: ["JSON", "YAML", "TOML", "CSV"],
  document: ["MD → HTML"],
};

const store = {
  get(key, fallback) {
    try {
      const v = localStorage.getItem(key);
      return v === null ? fallback : JSON.parse(v);
    } catch {
      return fallback;
    }
  },
  set(key, value) {
    try {
      localStorage.setItem(key, JSON.stringify(value));
    } catch {}
  },
};

const state = {
  files: new Map(), // id -> file
  order: [],
  nextId: 1,
  running: false,
  canceling: false,
  groupTarget: store.get("groupTarget", {}),
  settings: {
    quality: 85,
    maxSide: 0,
    maxSideMode: "0",
    outMode: "same",
    outDir: null,
    fast: true,
    mergePdf: false,
    gpu: true,
    ...store.get("settings", {}),
  },
  lastOutput: null,
  batch: null, // { files, started } while converting
  autoStart: new Set(), // ids sent from Explorer with a format, converted as soon as possible
};

/* ---------- formatting ---------- */

function fmtSize(bytes) {
  if (bytes == null) return "";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  let v = bytes;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(v < 10 && i > 0 ? 1 : 0)} ${units[i]}`;
}

function fmtTime(ms) {
  if (ms < 1000) return `${ms} ms`;
  const s = ms / 1000;
  if (s < 60) return `${s.toFixed(1)} s`;
  return `${Math.floor(s / 60)} min ${Math.round(s % 60)} s`;
}

const up = (ext) => ext.toUpperCase();

function toast(msg) {
  const el = $("#toast");
  el.textContent = msg;
  el.classList.add("show");
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => el.classList.remove("show"), 2600);
}

/* ---------- adding files ---------- */

/** `targets` (path -> format) comes from the Explorer menu: those files convert right away. */
async function addPaths(paths, targets = new Map()) {
  if (!paths?.length) return;
  const { files, skipped } = await invoke("inspect", { paths });
  const known = new Map([...state.files.values()].map((f) => [f.path, f]));
  let added = 0;
  for (const f of files) {
    const wanted = f.targets.includes(targets.get(f.path)) ? targets.get(f.path) : null;
    const old = known.get(f.path);
    if (old) {
      const busy = old.state === "queued" || old.state === "working";
      if (!wanted || (busy && old.target === wanted)) continue;
      if (!busy) {
        old.target = wanted;
        old.state = "idle";
        state.autoStart.add(old.id);
        continue;
      }
    }
    const preferred = state.groupTarget[f.kind];
    const file = {
      ...f,
      id: state.nextId++,
      target: wanted ?? (preferred && f.targets.includes(preferred) ? preferred : f.default_target),
      state: "idle",
      progress: 0,
      fresh: true,
    };
    known.set(f.path, file);
    state.files.set(file.id, file);
    state.order.push(file.id);
    if (wanted) state.autoStart.add(file.id);
    added++;
  }
  if (skipped) toast(t("skipped", skipped));
  else if (!added && !files.length) toast(t("noneSupported"));
  $("#summary").classList.add("hidden");
  renderAll();
}

/* ---------- files sent from Explorer ---------- */

// Explorer starts the app once per selected file, so wait for the burst to end.
function onIncoming() {
  clearTimeout(onIncoming.timer);
  onIncoming.timer = setTimeout(async () => {
    const items = await invoke("take_incoming");
    if (!items.length) return;
    showTab("files");
    await addPaths(
      items.map((i) => i.path),
      new Map(items.filter((i) => i.target).map((i) => [i.path, i.target])),
    );
    runAutoStart();
  }, 300);
}

function runAutoStart() {
  if (state.running || !state.autoStart.size) return;
  const files = [...state.autoStart].map((id) => state.files.get(id)).filter((f) => f && f.state !== "done");
  state.autoStart.clear();
  start(files);
}

async function pickFiles() {
  const picked = await tauri.dialog.open({ multiple: true, directory: false });
  if (picked) addPaths(Array.isArray(picked) ? picked : [picked]);
}

async function pickFolder() {
  const picked = await tauri.dialog.open({ multiple: true, directory: true });
  if (picked) addPaths(Array.isArray(picked) ? picked : [picked]);
}

/* ---------- thumbnails: only for rows on screen, a few at a time ---------- */

const thumbQueue = [];
let thumbsActive = 0;

function queueThumb(file) {
  if (file.thumbAsked || (file.kind !== "image" && file.kind !== "video")) return;
  file.thumbAsked = true;
  thumbQueue.push(file);
  pumpThumbs();
}

function pumpThumbs() {
  while (thumbsActive < 3 && thumbQueue.length) {
    const file = thumbQueue.shift();
    if (!rows.has(file.id)) {
      file.thumbAsked = false; // scrolled away before its turn
      continue;
    }
    thumbsActive++;
    invoke("thumbnail", { path: file.path })
      .then((url) => {
        if (!url) return;
        file.thumb = url;
        const box = rows.get(file.id)?.querySelector(".thumb");
        if (box) box.innerHTML = `<img src="${url}" alt="" />`;
      })
      .catch(() => {})
      .finally(() => {
        thumbsActive--;
        pumpThumbs();
      });
  }
}

/* ---------- rendering ---------- */

const ROW = 70; // row height + gap, same as in styles.css
const rows = new Map(); // id -> <li>, only for the rows on screen

function pending() {
  return state.order.map((id) => state.files.get(id)).filter((f) => f.state !== "done" && f.state !== "working");
}

function renderAll() {
  const has = state.order.length > 0;
  $("#dropzone").classList.toggle("hidden", has);
  $("#worklist").classList.toggle("hidden", !has);
  $("#list-count").textContent = t("filesCount", state.order.length);
  renderGroups();
  renderList();
  renderConvertButton();
}

function renderGroups() {
  const box = $("#groups");
  box.innerHTML = "";
  for (const kind of KINDS) {
    const files = state.order.map((id) => state.files.get(id)).filter((f) => f.kind === kind);
    if (!files.length) continue;
    const targets = [...new Set(files.flatMap((f) => f.targets))];
    const used = new Set(files.map((f) => f.target));
    const row = document.createElement("div");
    row.className = `group k-${kind}`;
    row.innerHTML = `<div class="group-name"><span class="kind-badge"><i>${icon(kind)}</i></span>${t("kind_" + kind)} <em>${files.length}</em></div>`;
    const chips = document.createElement("div");
    chips.className = "chips";
    for (const target of targets) {
      const b = document.createElement("button");
      b.className = "chip";
      if (used.size === 1 && used.has(target)) b.classList.add("on");
      else if (used.has(target)) b.classList.add("mixed");
      b.textContent = up(target);
      b.disabled = state.running;
      b.onclick = () => setGroupTarget(kind, target);
      chips.append(b);
    }
    // Small windows show this instead of the chips.
    const select = document.createElement("select");
    select.className = "target group-select";
    select.disabled = state.running;
    if (used.size > 1) select.append(new Option("…", "", true, true));
    for (const target of targets) select.append(new Option(up(target), target, false, used.size === 1 && used.has(target)));
    select.onchange = () => select.value && setGroupTarget(kind, select.value);
    row.append(chips, select);
    box.append(row);
  }
}

function setGroupTarget(kind, target) {
  state.groupTarget[kind] = target;
  store.set("groupTarget", state.groupTarget);
  for (const f of state.files.values()) {
    if (f.kind === kind && f.targets.includes(target) && f.target !== target) {
      f.target = target;
      if (f.state !== "working") f.state = "idle";
    }
  }
  renderAll();
}

/** Keeps only the visible rows in the page, so thousands of files scroll like ten. */
function renderList(refresh = true) {
  const list = $("#files");
  const inner = $("#files-inner");
  inner.style.height = `${Math.max(0, state.order.length * ROW - 6)}px`;
  const first = Math.max(0, Math.floor(list.scrollTop / ROW) - 4);
  const last = Math.min(state.order.length, Math.ceil((list.scrollTop + list.clientHeight) / ROW) + 4);
  const visible = new Set(state.order.slice(first, last));
  for (const [id, li] of rows) {
    if (!visible.has(id)) {
      li.remove();
      rows.delete(id);
    }
  }
  for (let i = first; i < last; i++) {
    const file = state.files.get(state.order[i]);
    let li = rows.get(file.id);
    const isNew = !li;
    if (isNew) {
      li = createRow(file);
      rows.set(file.id, li);
      inner.append(li);
      queueThumb(file);
    }
    li.style.top = `${i * ROW}px`;
    if (isNew || refresh) updateRow(file);
  }
}

function createRow(file) {
  const li = document.createElement("li");
  li.innerHTML = `
    <div class="thumb">${file.thumb ? `<img src="${file.thumb}" alt="" />` : `<span class="kind-badge"><i>${icon(file.kind)}</i></span>`}</div>
    <div class="file-info"><div class="file-name"></div><div class="file-meta"></div></div>
    <select class="target"></select>
    <div class="status"></div>
    <button class="icon-btn remove"><i>${icon("x")}</i></button>
    <span class="bar"></span>`;
  li.querySelector(".file-name").textContent = file.name;
  li.querySelector(".file-name").title = file.path;
  const select = li.querySelector(".target");
  for (const target of file.targets) {
    const o = document.createElement("option");
    o.value = target;
    o.textContent = up(target);
    select.append(o);
  }
  select.onchange = () => {
    file.target = select.value;
    file.state = "idle";
    renderGroups();
    updateRow(file);
    renderConvertButton();
  };
  li.querySelector(".remove").onclick = () => {
    state.files.delete(file.id);
    state.order.splice(state.order.indexOf(file.id), 1);
    renderAll();
  };
  return li;
}

function updateRow(file) {
  const li = rows.get(file.id);
  if (!li) return;
  li.className = `file k-${file.kind} ${file.state}${file.fresh ? " fresh" : ""}`;
  if (file.fresh) setTimeout(() => (file.fresh = false), 300);
  const select = li.querySelector(".target");
  select.value = file.target;
  select.disabled = state.running;
  li.querySelector(".remove").disabled = file.state === "working" || file.state === "queued";
  li.querySelector(".remove").title = t("remove");

  const meta = li.querySelector(".file-meta");
  if (file.state === "done" && file.outSize != null) {
    const delta = file.size ? Math.round(((file.outSize - file.size) / file.size) * 100) : 0;
    const sign = delta > 0 ? "+" : "";
    // Size change only means something for media; text formats just change shape.
    const change = file.kind === "data" || file.kind === "document" ? "" : ` <span>(${sign}${delta}%)</span>`;
    meta.innerHTML = `${up(file.ext)} ${fmtSize(file.size)} <span class="arrow">→</span> ${up(file.target)} ${fmtSize(file.outSize)}${change}`;
  } else if (file.state === "error") {
    meta.innerHTML = "";
    const err = document.createElement("span");
    err.className = "err";
    err.textContent = file.error;
    meta.append(err);
    meta.title = file.error;
  } else {
    meta.textContent = `${up(file.ext)} · ${fmtSize(file.size)}`;
  }

  const status = li.querySelector(".status");
  const bar = li.querySelector(".bar");
  bar.classList.toggle("indeterminate", file.state === "working" && file.progress < 0);
  bar.style.width = file.state === "working" && file.progress >= 0 ? `${Math.round(file.progress * 100)}%` : file.state === "done" ? "100%" : "0";
  switch (file.state) {
    case "queued":
      status.textContent = t("queued");
      break;
    case "working":
      status.textContent = file.progress >= 0 ? `${Math.round(file.progress * 100)}%` : t("working");
      break;
    case "done": {
      status.innerHTML = "";
      const link = document.createElement("button");
      link.className = "link";
      link.innerHTML = `<i>${icon("check")}</i><span>${t("show")}</span>`;
      link.title = t("show");
      link.onclick = () => tauri.opener.revealItemInDir(file.output);
      status.append(link);
      break;
    }
    case "error":
      status.innerHTML = `<i>${icon("alert")}</i><span>${t("error")}</span>`;
      break;
    case "canceled":
      status.innerHTML = `<i>${icon("ban")}</i><span>${t("canceled")}</span>`;
      break;
    default:
      status.textContent = "";
  }
}

function renderConvertButton() {
  const btn = $("#convert");
  const label = $("#convert-label");
  const iconEl = btn.querySelector("i");
  if (state.running) {
    btn.disabled = state.canceling;
    btn.classList.add("stop");
    label.textContent = state.canceling ? t("canceling") : t("cancel");
    iconEl.innerHTML = icon("stop");
  } else {
    const n = pending().length;
    btn.disabled = n === 0;
    btn.classList.remove("stop");
    label.textContent = n ? t("convertN", n) : t("convert");
    iconEl.innerHTML = icon("zap");
  }
  $("#btn-clear-done").classList.toggle("hidden", ![...state.files.values()].some((f) => f.state === "done"));
}

/* ---------- converting ---------- */

async function startOrStop() {
  if (!state.running) return start(pending());
  state.canceling = true;
  renderConvertButton();
  await invoke("cancel");
}

async function start(todo) {
  if (state.running || !todo.length) return;
  const s = state.settings;
  if (s.outMode === "other" && !s.outDir) {
    await chooseOutDir();
    if (!state.settings.outDir) return;
  }
  for (const f of todo) {
    f.state = "queued";
    f.progress = 0;
    f.error = null;
  }
  state.running = true;
  state.canceling = false;
  state.batch = { files: todo, started: Date.now() };
  $("#summary").classList.add("hidden");
  renderAll();
  renderTotal();
  try {
    await invoke("convert", {
      jobs: todo.map((f) => ({ id: f.id, path: f.path, target: f.target })),
      options: {
        quality: s.quality,
        maxSide: s.maxSide,
        outDir: s.outMode === "other" ? s.outDir : null,
        fast: s.fast,
        mergePdf: s.mergePdf,
        gpu: s.gpu,
      },
    });
  } catch (e) {
    state.running = false;
    state.batch = null;
    for (const f of todo) f.state = "idle";
    toast(String(e));
    renderAll();
    renderTotal();
  }
}

/** Overall progress: in the side panel and on the taskbar button. */
function renderTotal() {
  const batch = state.batch;
  $("#total").classList.toggle("hidden", !batch);
  if (!batch) {
    appWindow.setProgressBar({ status: "none" }).catch(() => {});
    return;
  }
  // Bigger files count for more; the constant keeps tiny ones from counting for nothing.
  let all = 0;
  let ready = 0;
  let finished = 0;
  for (const f of batch.files) {
    const weight = f.size + 300_000;
    all += weight;
    if (f.state === "working") ready += weight * Math.max(0, f.progress);
    else if (f.state !== "queued") {
      ready += weight;
      finished++;
    }
  }
  const part = ready / all;
  const elapsed = Date.now() - batch.started;
  $("#total-label").textContent = t("totalProgress", finished, batch.files.length);
  $("#total-eta").textContent = elapsed > 2500 && part > 0.03 ? t("timeLeft", fmtTime(Math.max(1000, (elapsed * (1 - part)) / part))) : "";
  $("#total-bar").style.width = `${part * 100}%`;
  appWindow.setProgressBar({ status: "normal", progress: Math.round(part * 100) }).catch(() => {});
}

// Small files finish by the hundred per second; draw them together. Not requestAnimationFrame,
// which stops while the window is minimized, exactly when the taskbar progress matters.
const dirty = new Set();
let flushTimer = 0;

function flush() {
  flushTimer = 0;
  for (const file of dirty) updateRow(file);
  dirty.clear();
  if (state.batch) renderTotal();
}

listen("job", ({ payload: e }) => {
  const file = state.files.get(e.id);
  if (!file) return;
  file.state = e.state;
  file.progress = e.progress;
  if (e.output) {
    file.output = e.output;
    state.lastOutput = e.output;
  }
  if (e.outSize != null) file.outSize = e.outSize;
  file.error = e.error;
  dirty.add(file);
  flushTimer ||= setTimeout(flush, 60);
});

listen("batch", ({ payload: e }) => {
  state.running = false;
  state.canceling = false;
  state.batch = null;
  renderAll();
  renderTotal();
  if (!document.hasFocus()) appWindow.requestUserAttention(2).catch(() => {}); // flash the taskbar button
  const box = $("#summary");
  const parts = [`<span>${t("summary", e.done, `<b>${fmtTime(e.millis)}</b>`)}</span>`];
  if (e.failed) parts.push(`<span class="bad">${t("summaryFailed", e.failed)}</span>`);
  if (e.canceled) parts.push(`<span>${t("summaryCanceled", e.canceled)}</span>`);
  box.innerHTML = parts.join("");
  if (e.done && state.lastOutput) {
    const b = document.createElement("button");
    b.innerHTML = `<i data-icon="folder"></i>${t("openFolder")}`;
    const out = state.lastOutput;
    b.onclick = () => tauri.opener.revealItemInDir(out);
    box.append(b);
    hydrateIcons(box);
  }
  box.classList.remove("hidden");
  if (e.canceled) state.autoStart.clear();
  runAutoStart();
});

/* ---------- settings ---------- */

function saveSettings() {
  store.set("settings", state.settings);
}

function bindSettings() {
  const s = state.settings;
  const q = $("#quality");
  const paintQuality = () => {
    $("#quality-out").textContent = q.value;
    q.style.setProperty("--fill", `${((q.value - q.min) / (q.max - q.min)) * 100}%`);
  };
  q.value = s.quality;
  paintQuality();
  q.oninput = () => {
    s.quality = Number(q.value);
    paintQuality();
    saveSettings();
  };

  const seg = $("#maxside");
  const custom = $("#maxside-custom");
  const paintMax = () => {
    seg.querySelectorAll("button").forEach((b) => b.classList.toggle("on", b.dataset.v === s.maxSideMode));
    custom.classList.toggle("hidden", s.maxSideMode !== "custom");
    if (s.maxSideMode === "custom") custom.value = s.maxSide || "";
  };
  seg.onclick = (e) => {
    const b = e.target.closest("button");
    if (!b) return;
    s.maxSideMode = b.dataset.v;
    s.maxSide = b.dataset.v === "custom" ? Number(custom.value) || 0 : Number(b.dataset.v);
    paintMax();
    if (b.dataset.v === "custom") custom.focus();
    saveSettings();
  };
  custom.oninput = () => {
    s.maxSide = Math.max(0, Math.round(Number(custom.value) || 0));
    saveSettings();
  };
  paintMax();

  const outSeg = $("#outmode");
  outSeg.onclick = async (e) => {
    const b = e.target.closest("button");
    if (!b) return;
    if (b.dataset.v === "other" && !s.outDir) await chooseOutDir();
    else s.outMode = b.dataset.v;
    paintOut();
    saveSettings();
  };
  $("#outdir").onclick = chooseOutDir;
  paintOut();

  for (const [id, key] of [
    ["#fast", "fast"],
    ["#merge-pdf", "mergePdf"],
    ["#gpu", "gpu"],
  ]) {
    const el = $(id);
    el.checked = s[key];
    el.onchange = () => {
      s[key] = el.checked;
      saveSettings();
    };
  }
  invoke("gpu_available").then((ok) => $("#gpu-row").classList.toggle("hidden", !ok));

  // Lives in the registry, not in our settings: the installer turns it on.
  const menu = $("#explorer-menu");
  invoke("explorer_menu").then((on) => (menu.checked = on));
  menu.onchange = () =>
    invoke("set_explorer_menu", { enabled: menu.checked }).catch((e) => {
      menu.checked = !menu.checked;
      toast(String(e));
    });
}

function paintOut() {
  const s = state.settings;
  $("#outmode")
    .querySelectorAll("button")
    .forEach((b) => b.classList.toggle("on", b.dataset.v === s.outMode));
  const dir = $("#outdir");
  dir.classList.toggle("hidden", s.outMode !== "other" || !s.outDir);
  $("#outdir-name").textContent = s.outDir ?? "";
  dir.title = s.outDir ?? "";
}

async function chooseOutDir() {
  const picked = await tauri.dialog.open({ directory: true, multiple: false });
  if (picked) {
    state.settings.outDir = picked;
    state.settings.outMode = "other";
    saveSettings();
  }
  paintOut();
}

/* ---------- chrome: title bar, tabs, language, drag & drop ---------- */

function bindWindow() {
  const actions = {
    minimize: () => appWindow.minimize(),
    maximize: () => appWindow.toggleMaximize(),
    close: () => appWindow.close(),
  };
  document.querySelectorAll("[data-window]").forEach((b) => (b.onclick = actions[b.dataset.window]));
  const paint = async () => document.body.classList.toggle("maximized", await appWindow.isMaximized());
  appWindow.onResized(paint);
  paint();
  window.addEventListener("focus", () => document.body.classList.remove("unfocused"));
  window.addEventListener("blur", () => document.body.classList.add("unfocused"));
  // Covers our button, Alt+F4 and the taskbar alike.
  appWindow.onCloseRequested(async (event) => {
    if (state.running && !(await tauri.dialog.ask(t("closeWhileRunning"), { title: "Ultimate Convertor", kind: "warning" }))) {
      event.preventDefault();
    }
  });
}

function moveGlider() {
  const active = document.querySelector(".tab.active");
  const glider = document.querySelector(".tab-glider");
  glider.style.width = `${active.offsetWidth}px`;
  glider.style.transform = `translateX(${active.offsetLeft}px)`;
}

function showTab(name) {
  document.querySelectorAll(".tab").forEach((b) => b.classList.toggle("active", b.dataset.tab === name));
  document.querySelectorAll(".panel").forEach((p) => p.classList.toggle("active", p.id === `panel-${name}`));
  moveGlider();
}

function applyLanguage() {
  applyStatic();
  document.querySelectorAll("[data-lang]").forEach((b) => b.classList.toggle("on", b.dataset.lang === lang));
  renderAll();
  renderTotal();
  refreshTools();
  requestAnimationFrame(moveGlider);
}

function renderFormatCloud() {
  const box = $("#format-cloud");
  box.innerHTML = KINDS.flatMap((k) => FORMAT_CLOUD[k].map((f) => `<span class="k-${k}">${f}</span>`)).join("");
}

async function bindDragDrop() {
  const main = document.querySelector(".files-main");
  await tauri.webview.getCurrentWebview().onDragDropEvent(({ payload }) => {
    if (payload.type === "enter" || payload.type === "over") {
      showTab("files");
      main.classList.add("dragging");
    } else if (payload.type === "drop") {
      main.classList.remove("dragging");
      addPaths(payload.paths);
    } else {
      main.classList.remove("dragging");
    }
  });
}

function bindActions() {
  document.addEventListener("click", (e) => {
    const action = e.target.closest("[data-action]")?.dataset.action;
    if (action === "pick-files") pickFiles();
    else if (action === "pick-folder") pickFolder();
    else if (action === "toggle-settings") $("#settings").classList.toggle("open");
    else if (action === "clear" && !state.running) {
      state.files.clear();
      state.order = [];
      $("#summary").classList.add("hidden");
      renderAll();
    } else if (action === "clear-done") {
      for (const f of [...state.files.values()]) if (f.state === "done") state.files.delete(f.id);
      state.order = state.order.filter((id) => state.files.has(id));
      renderAll();
    }
  });
  $("#convert").onclick = startOrStop;
  document.querySelectorAll(".tab").forEach((b) => (b.onclick = () => showTab(b.dataset.tab)));
  document.querySelectorAll("[data-lang]").forEach(
    (b) =>
      (b.onclick = () => {
        setLang(b.dataset.lang);
        applyLanguage();
      }),
  );
  document.addEventListener("keydown", (e) => {
    if (e.ctrlKey && e.key.toLowerCase() === "o") {
      e.preventDefault();
      pickFiles();
    } else if (e.ctrlKey && e.key === "Enter") {
      e.preventDefault();
      startOrStop();
    } else if (e.ctrlKey && /^[1-4]$/.test(e.key)) {
      e.preventDefault();
      showTab(document.querySelectorAll(".tab")[e.key - 1].dataset.tab);
    }
  });
  window.addEventListener("resize", moveGlider);
  const list = $("#files");
  list.addEventListener("scroll", () => renderList(false), { passive: true });
  new ResizeObserver(() => renderList(false)).observe(list);
}

hydrateIcons();
renderFormatCloud();
bindSettings();
bindActions();
bindWindow();
initTools();
applyLanguage();
bindDragDrop();
listen("incoming", onIncoming);
onIncoming();
