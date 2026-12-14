"use strict";

const $ = (id) => document.getElementById(id);
const state = {
  file: null,
  view: "split",
  picking: null,
  previewTimer: 0,
  previewSeq: 0,
  originalSeq: 0,
  originalPixels: null,
  backgroundReady: false,
  server: {},
};

/* ---------- server calls ---------- */

async function api(url, options = {}) {
  let response;
  try {
    response = await fetch(url, options);
  } catch {
    throw new Error("Cannot reach Mediaforge. Is the server still running?");
  }
  if (!response.ok) {
    let text = `Request failed (${response.status}).`;
    try { text = (await response.json()).error || text; } catch { /* not JSON */ }
    throw new Error(text);
  }
  return response;
}

const postJson = (url, body) =>
  api(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });

// Like api(), but reports how much of an upload has been sent.
function send(url, form, onProgress) {
  return new Promise((resolve, reject) => {
    const request = new XMLHttpRequest();
    request.open("POST", url);
    request.responseType = "json";
    request.upload.onprogress = (e) => e.lengthComputable && onProgress(e.loaded / e.total);
    request.onerror = () => reject(new Error("The upload was interrupted. Check the connection and try again."));
    request.onload = () => {
      if (request.status < 300) return resolve(request.response);
      reject(new Error(request.response?.error || `Upload failed (${request.status}).`));
    };
    request.send(form);
  });
}

/* ---------- helpers ---------- */

const bytes = (n) => {
  if (n < 1000) return `${n} B`;
  if (n < 1e6) return `${(n / 1e3).toFixed(0)} KB`;
  if (n < 1e9) return `${(n / 1e6).toFixed(2)} MB`;
  return `${(n / 1e9).toFixed(2)} GB`;
};
const num = (id) => Number($(id).value) || 0;
const checked = (id) => $(id).checked;
const on = (tool) => checked(`on-${tool}`);

function showMessage(text) {
  $("message").textContent = text || "";
  $("message").hidden = !text;
}

/* ---------- options ---------- */

function outputFormat() {
  const v = $("output").value;
  return v === "custom" ? $("custom").value.trim().replace(/^\./, "") || "same" : v;
}

function options() {
  const o = { output: outputFormat(), time: num("time") };
  if (on("resize")) {
    o.resize = { width: num("r-width"), height: num("r-height"), percent: num("r-percent"), mode: $("r-mode").value };
  }
  if (on("compress")) o.compress = { quality: num("c-quality"), target_mb: num("c-target") };
  if (on("chroma")) {
    let background = $("k-background").value;
    if (background === "image" && !state.backgroundReady) background = "transparent";
    o.chroma = {
      color: $("k-color").value,
      tolerance: num("k-tolerance"),
      softness: num("k-softness"),
      despill: num("k-despill"),
      background,
      bg_color: $("k-bgcolor").value,
    };
  }
  if (on("color")) {
    o.color = {
      mode: $("v-mode").value,
      from: $("v-from").value,
      to: $("v-to").value,
      tolerance: num("v-tolerance"),
      softness: num("v-softness"),
      keep_shading: checked("v-shade"),
    };
  }
  if (on("corrupt")) {
    const kind = state.file?.kind;
    o.corrupt = {
      datamosh: checked("x-datamosh") && kind === "video",
      bitstream: checked("x-bitstream") && kind !== "audio",
      signal: checked("x-signal") && kind !== "audio",
      pixelsort: checked("x-pixelsort") && kind !== "audio",
      audio: checked("x-audio") && !!state.file?.has_audio,
      intensity: num("x-intensity"),
      seed: Math.max(0, Math.floor(num("x-seed"))),
    };
  }
  if (on("time")) {
    o.trim = { start: num("t-start"), end: num("t-end") };
    if (num("t-fps") > 0) o.fps = num("t-fps");
    o.mute = checked("t-mute");
  }
  return o;
}

/* ---------- formats ---------- */

async function loadFormats() {
  const formats = await (await api("/api/formats")).json();
  state.server = formats.server;
  if (state.server.remote) {
    const kept = state.server.keep_minutes;
    document.querySelector("header p").textContent = "Convert, resize, key and wreck your media." +
      (kept ? ` Uploads are deleted after ${Math.round(kept)} idle minutes.` : "");
  }
  const select = $("output");
  const add = (parent, value, label) => parent.append(new Option(label, value));
  add(select, "same", "Same as the original");
  const group = (label, list, extra = []) => {
    const g = document.createElement("optgroup");
    g.label = label;
    for (const f of list) add(g, f, f.toUpperCase());
    for (const [value, text] of extra) add(g, value, text);
    select.append(g);
  };
  group("Picture", formats.image);
  group("Video", formats.video);
  group("Moving picture", formats.animation);
  group("Audio", formats.audio);
  group("More", [], [["frames", "Every frame as PNG (zip)"], ["custom", "Another extension"]]);
}

function formatHint() {
  const kind = state.file?.kind;
  const format = outputFormat();
  const video = ["mp4", "webm", "mov", "mkv", "avi", "m4v", "wmv", "flv", "mpg", "ts", "ogv", "3gp"];
  const pictures = ["png", "jpg", "webp", "avif", "jxl", "bmp", "tiff", "tga", "ico", "qoi", "ppm"];
  let text = "";
  if (kind === "audio" && video.includes(format)) text = "Audio becomes a video of its waveform.";
  else if (kind === "audio" && pictures.includes(format)) text = "Audio becomes a picture of its waveform.";
  else if (kind === "video" && pictures.includes(format) && format !== "webp") text = "Saves the single frame shown in the preview.";
  else if (kind === "image" && video.includes(format)) text = "The picture is held for three seconds.";
  $("formathint").textContent = text;
  $("formathint").hidden = !text;
  $("customrow").hidden = $("output").value !== "custom";
}

/* ---------- preview ---------- */

function fitFrame() {
  const img = $("after").naturalWidth ? $("after") : $("before");
  if (!img.naturalWidth) return;
  const shown = state.view === "before" ? $("before") : img;
  if (!shown.naturalWidth) return;
  const stage = $("stage").getBoundingClientRect();
  const scale = Math.min((stage.width - 16) / shown.naturalWidth, (stage.height - 16) / shown.naturalHeight, 4);
  $("frame").style.width = `${shown.naturalWidth * scale}px`;
  $("frame").style.height = `${shown.naturalHeight * scale}px`;
}

function setView(view) {
  const a = $("after"), b = $("before");
  // A wipe only lines up when both pictures have the same shape.
  const comparable = a.naturalWidth && b.naturalWidth &&
    Math.abs(a.naturalWidth / a.naturalHeight - b.naturalWidth / b.naturalHeight) < 0.02;
  state.view = view;
  const effective = view === "split" && !comparable ? "after" : view;
  $("frame").dataset.view = effective;
  for (const button of document.querySelectorAll("[data-view]")) {
    if (button.tagName === "BUTTON") button.setAttribute("aria-pressed", String(button.dataset.view === effective));
  }
  fitFrame();
}

async function loadImage(img, blob) {
  const old = img.src;
  const url = URL.createObjectURL(blob);
  img.src = url;
  try { await img.decode(); } catch { /* shown as broken image */ }
  if (old.startsWith("blob:")) URL.revokeObjectURL(old);
}

async function loadOriginal() {
  const file = state.file;
  if (!file || file.kind === "audio") return;
  const seq = ++state.originalSeq;
  const response = await postJson(`/api/files/${file.id}/preview`, { original: true, time: num("time") });
  const blob = await response.blob();
  if (seq !== state.originalSeq || state.file !== file) return;
  await loadImage($("before"), blob);
  const canvas = document.createElement("canvas");
  canvas.width = $("before").naturalWidth;
  canvas.height = $("before").naturalHeight;
  state.originalPixels = canvas.getContext("2d", { willReadFrequently: true });
  state.originalPixels.drawImage($("before"), 0, 0);
}

async function updatePreview() {
  const file = state.file;
  if (!file || file.kind === "audio") return;
  const seq = ++state.previewSeq;
  $("busy").hidden = false;
  try {
    const response = await postJson(`/api/files/${file.id}/preview`, { options: options(), time: num("time") });
    const blob = await response.blob();
    if (seq !== state.previewSeq) return;
    await loadImage($("after"), blob);
    showMessage("");
    $("frame").hidden = false;
    setView(state.view);
  } catch (error) {
    if (seq === state.previewSeq) showMessage(error.message);
  } finally {
    if (seq === state.previewSeq) $("busy").hidden = true;
  }
}

function queuePreview() {
  clearTimeout(state.previewTimer);
  state.previewTimer = setTimeout(updatePreview, 300);
}

/* ---------- loading files ---------- */

async function show(file) {
  state.file = file;
  state.originalPixels = null;
  state.backgroundReady = false;
  state.previewSeq++;
  $("k-bgimage").value = "";
  $("empty").hidden = true;
  $("frame").hidden = true;
  $("after").removeAttribute("src");
  $("before").removeAttribute("src");
  showMessage("");

  const parts = [file.name, bytes(file.size)];
  if (file.kind !== "audio") parts.push(`${file.width}×${file.height}`);
  if (file.duration > 0) parts.push(`${file.duration.toFixed(1)}s`);
  if (file.kind === "video") parts.push(`${Math.round(file.fps * 100) / 100} fps`);
  if (file.kind === "video" && !file.has_audio) parts.push("no audio");
  $("info").textContent = parts.join(", ");

  $("time").max = Math.max(0, file.duration - 1 / (file.fps || 25)).toFixed(2);
  $("time").value = Math.min(file.duration / 3, Number($("time").max)).toFixed(2);
  $("timeout").textContent = `${num("time").toFixed(1)}s`;
  $("scrubrow").hidden = file.kind !== "video";
  $("viewbar").hidden = file.kind === "audio";
  $("export").disabled = false;

  const gate = (id, usable) => {
    $(id).disabled = !usable;
    $(id).closest(".check").classList.toggle("off", !usable);
  };
  gate("x-datamosh", file.kind === "video");
  gate("x-bitstream", file.kind !== "audio");
  gate("x-signal", file.kind !== "audio");
  gate("x-pixelsort", file.kind !== "audio");
  gate("x-audio", file.has_audio);
  if (file.kind === "image" && !["x-bitstream", "x-signal", "x-pixelsort"].some(checked)) $("x-bitstream").checked = true;
  if (file.kind === "audio") $("x-audio").checked = true;

  formatHint();
  if (file.kind === "audio") {
    showMessage("Audio file loaded.\nChoose a format and export. Corrupt can glitch the sound.");
    return;
  }
  try {
    await loadOriginal();
    await updatePreview();
  } catch (error) {
    showMessage(error.message);
  }
}

async function upload(blob) {
  if (!blob) return;
  const limit = state.server.max_upload;
  if (limit && blob.size > limit) {
    showMessage(`That file is ${bytes(blob.size)}. This server accepts up to ${bytes(limit)}.`);
    return;
  }
  $("empty").hidden = true;
  $("frame").hidden = true;
  $("export").disabled = true;
  showMessage(`Reading ${blob.name}`);
  const form = new FormData();
  form.append("file", blob);
  try {
    const file = await send("/api/files", form, (done) =>
      showMessage(done < 1 ? `Uploading ${blob.name}, ${Math.round(done * 100)}%` : `Reading ${blob.name}`));
    await show(file);
  } catch (error) {
    if (state.file) await show(state.file);
    else $("empty").hidden = false;
    showMessage(error.message);
  }
}

/* ---------- exports ---------- */

const PLAYABLE = {
  video: ["mp4", "webm", "mov", "m4v", "ogv"],
  img: ["png", "jpg", "gif", "webp", "avif", "bmp", "ico", "apng"],
  audio: ["mp3", "wav", "flac", "ogg", "opus", "m4a", "aac"],
};

function el(tag, props = {}, ...children) {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
}

async function startExport() {
  const file = state.file;
  if (!file) return;
  $("exports-title").hidden = false;
  const title = el("strong", { textContent: file.name });
  const cancel = el("button", { type: "button", textContent: "Cancel" });
  const bar = el("progress", { max: 1, value: 0 });
  const status = el("p", { textContent: "Waiting" });
  const card = el("li", { className: "job" }, el("header", {}, title, cancel), bar, status);
  $("jobs").prepend(card);
  card.scrollIntoView({ block: "nearest", behavior: "smooth" });

  const fail = (text) => {
    bar.remove();
    cancel.remove();
    status.textContent = text;
    status.className = "bad";
  };

  let id;
  try {
    id = (await (await postJson("/api/jobs", { file_id: file.id, options: options() })).json()).id;
  } catch (error) {
    fail(error.message);
    return;
  }
  cancel.onclick = () => api(`/api/jobs/${id}`, { method: "DELETE" }).catch(() => {});

  let misses = 0;
  for (;;) {
    await new Promise((r) => setTimeout(r, 400));
    let job;
    try {
      job = await (await api(`/api/jobs/${id}`)).json();
      misses = 0;
    } catch (error) {
      if (++misses < 5) continue;
      fail(error.message);
      return;
    }
    if (job.status === "error") return fail(job.error);
    if (job.status === "cancelled") return fail("Cancelled.");
    if (job.status !== "done") {
      bar.value = job.progress;
      status.textContent = `${job.stage}, ${Math.round(job.progress * 100)}%`;
      continue;
    }
    finish(card, id, job, file);
    return;
  }
}

function finish(card, id, job, file) {
  const url = `/api/jobs/${id}/result`;
  const ext = job.name.split(".").pop();
  const change = file.size ? Math.round((job.size / file.size - 1) * 100) : 0;
  const summary = `${bytes(job.size)}, ${Math.abs(change)}% ${change <= 0 ? "smaller" : "larger"} than the original.`;
  card.replaceChildren(el("header", {}, el("strong", { textContent: job.name })));

  const cannot = () => el("p", { textContent: `This browser cannot show .${ext} files. Download it to open it.` });
  const tag = Object.keys(PLAYABLE).find((k) => PLAYABLE[k].includes(ext));
  if (tag) {
    const media = el(tag, { src: url });
    if (tag !== "img") media.controls = true;
    if (tag === "video") { media.loop = true; media.playsInline = true; }
    if (tag === "img") media.alt = job.name;
    media.onerror = () => media.replaceWith(cannot());
    card.append(media);
  } else if (ext !== "zip") {
    card.append(cannot());
  }
  card.append(el("p", { textContent: job.note ? `${summary}\n${job.note}` : summary }));

  const actions = el("div", { className: "actions" },
    el("a", { className: "download", href: `${url}?download=1`, textContent: "Download" }));
  if (ext !== "zip") {
    const again = el("button", { type: "button", textContent: "Edit this result" });
    again.onclick = async () => {
      again.disabled = true;
      try {
        const next = await (await api(`/api/jobs/${id}/reuse`, { method: "POST" })).json();
        // Start clean so the same effects are not applied twice by surprise.
        $("tools").reset();
        syncControls();
        await show(next);
        scrollTo({ top: 0, behavior: "smooth" });
      } catch (error) {
        showMessage(error.message);
      }
      again.disabled = false;
    };
    actions.append(again);
  }
  card.append(actions);
}

/* ---------- controls ---------- */

function syncControls() {
  for (const tool of document.querySelectorAll("[data-tool]")) {
    tool.classList.toggle("on", on(tool.dataset.tool));
  }
  for (const slider of document.querySelectorAll(".slider")) {
    slider.querySelector("output").textContent = slider.querySelector("input").value;
  }
  const mode = $("v-mode").value;
  const needsFrom = mode !== "invert";
  const needsTo = ["replace", "swap", "duotone"].includes(mode);
  $("v-from-row").hidden = !needsFrom;
  $("v-to-row").hidden = !needsTo;
  $("v-match").hidden = !["invert_only", "replace", "swap"].includes(mode);
  $("v-shade-row").hidden = !["replace", "swap"].includes(mode);
  $("v-from-label").textContent = mode === "duotone" ? "Shadows become" : mode === "swap" ? "First colour" : mode === "invert_only" ? "Colour to invert" : "From colour";
  $("v-to-label").textContent = mode === "duotone" ? "Highlights become" : mode === "swap" ? "Second colour" : "To colour";
  $("k-bgcolor-row").hidden = $("k-background").value !== "color";
  $("k-bgimage-row").hidden = $("k-background").value !== "image";
  $("x-hint").textContent = state.file?.kind === "video" && (checked("x-datamosh") || checked("x-bitstream"))
    ? "Datamosh and broken data only show in the exported video, not the preview. The export plays in any player."
    : "The exported file is re-encoded, so it plays normally in any player.";
  formatHint();
}

function stopPicking() {
  state.picking = null;
  $("frame").classList.remove("picking");
  for (const b of document.querySelectorAll(".pick")) b.classList.remove("active");
}

$("tools").addEventListener("input", (event) => {
  syncControls();
  if (event.target.type === "file") return;
  if (event.target.id === "r-preset") {
    const v = event.target.value;
    if (!v) return;
    $("r-percent").value = v.startsWith("p") ? v.slice(1) : "";
    const [w, h] = v.startsWith("p") ? ["", ""] : v.split("x");
    $("r-width").value = w;
    $("r-height").value = h;
  }
  queuePreview();
});
$("tools").addEventListener("change", syncControls);
$("tools").addEventListener("submit", (event) => {
  event.preventDefault();
  startExport();
});

$("k-bgimage").addEventListener("change", async () => {
  const image = $("k-bgimage").files[0];
  if (!image || !state.file) return;
  const form = new FormData();
  form.append("file", image);
  try {
    await api(`/api/files/${state.file.id}/background`, { method: "POST", body: form });
    state.backgroundReady = true;
    queuePreview();
  } catch (error) {
    state.backgroundReady = false;
    showMessage(error.message);
  }
});

$("reroll").addEventListener("click", () => {
  $("x-seed").value = Math.floor(Math.random() * 1e6);
  queuePreview();
});

for (const button of document.querySelectorAll(".pick")) {
  button.addEventListener("click", () => {
    const again = state.picking?.target === button.dataset.pick;
    const previous = state.picking?.view ?? state.view;
    stopPicking();
    if (again || !state.originalPixels) return setView(previous);
    state.picking = { target: button.dataset.pick, view: previous };
    button.classList.add("active");
    $("frame").classList.add("picking");
    // Colours are always sampled from the untouched picture.
    setView("before");
    $("stage").scrollIntoView({ block: "nearest", behavior: "smooth" });
  });
}

function dragSplit(event) {
  const box = $("frame").getBoundingClientRect();
  const x = Math.min(1, Math.max(0, (event.clientX - box.left) / box.width));
  $("frame").style.setProperty("--split", `${x * 100}%`);
}

$("frame").addEventListener("pointerdown", (event) => {
  event.preventDefault();
  if (state.picking) {
    const box = $("frame").getBoundingClientRect();
    const canvas = state.originalPixels.canvas;
    const x = Math.min(canvas.width - 1, Math.max(0, Math.floor(((event.clientX - box.left) / box.width) * canvas.width)));
    const y = Math.min(canvas.height - 1, Math.max(0, Math.floor(((event.clientY - box.top) / box.height) * canvas.height)));
    const [r, g, b] = state.originalPixels.getImageData(x, y, 1, 1).data;
    $(state.picking.target).value = "#" + [r, g, b].map((v) => v.toString(16).padStart(2, "0")).join("");
    const view = state.picking.view;
    stopPicking();
    setView(view);
    queuePreview();
    return;
  }
  if ($("frame").dataset.view === "split") {
    $("frame").setPointerCapture(event.pointerId);
    dragSplit(event);
  }
});
$("frame").addEventListener("pointermove", (event) => {
  if ($("frame").hasPointerCapture(event.pointerId)) dragSplit(event);
});

for (const button of document.querySelectorAll("button[data-view]")) {
  button.addEventListener("click", () => {
    stopPicking();
    setView(button.dataset.view);
  });
}

let scrubTimer = 0;
$("time").addEventListener("input", () => {
  $("timeout").textContent = `${num("time").toFixed(1)}s`;
  clearTimeout(scrubTimer);
  scrubTimer = setTimeout(async () => {
    try {
      await loadOriginal();
      await updatePreview();
    } catch (error) {
      showMessage(error.message);
    }
  }, 250);
});

$("choose").addEventListener("click", () => $("file").click());
$("open").addEventListener("click", () => $("file").click());
$("file").addEventListener("change", () => {
  upload($("file").files[0]);
  $("file").value = "";
});

addEventListener("dragover", (event) => {
  event.preventDefault();
  $("stage").classList.add("over");
});
addEventListener("dragleave", (event) => {
  if (!event.relatedTarget) $("stage").classList.remove("over");
});
addEventListener("drop", (event) => {
  event.preventDefault();
  $("stage").classList.remove("over");
  upload(event.dataTransfer.files[0]);
});
addEventListener("resize", fitFrame);
addEventListener("keydown", (event) => {
  if (event.key === "Escape" && state.picking) {
    const view = state.picking.view;
    stopPicking();
    setView(view);
  }
});

syncControls();
loadFormats().catch((error) => showMessage(error.message));
