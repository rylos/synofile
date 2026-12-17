// Quick Look: Space shows the file under the cursor without leaving the
// folder; the arrows move to the previous and next file.

import { api } from "./api.js";
import { t, count, LOCALE } from "./i18n.js";
import { esc, size, dateTime, int, shortDuration } from "./format.js";
import { svg, iconHTML, kindLabel, previewKind } from "./icons.js";
import { h, $ } from "./ui.js";
import { isHeic, heicURL } from "./heic.js";
import { imageViewer } from "./zoom.js";
import { isBrowsable } from "./archive.js";

export function quickLook(pane, onDownload) {
  const files = pane.visible.filter((e) => e.kind !== "d" && !e.link_dir);
  if (!files.length) return;
  const start = pane.visible[pane.cursor];
  let index = Math.max(0, files.indexOf(start));
  const dlg = h(`<dialog class="quick"><div class="ql">
    <div class="ql-head"><div class="t"><b></b><small></small></div>
      <div class="ql-zoom" hidden>
        <button class="icon-btn zout" title="${t("Riduci")} (−)">${svg("zoomOut")}</button>
        <button class="pct" title="100% (1)"></button>
        <button class="icon-btn zin" title="${t("Ingrandisci")} (+)">${svg("zoomIn")}</button>
        <button class="icon-btn zfit" title="${t("Adatta alla finestra")} (0)">${svg("fit")}</button>
      </div>
      <div class="ql-tracks" hidden></div>
      <button class="icon-btn ql-stats-btn" hidden title="${t("Dettagli tecnici")} (I)" aria-pressed="false">${svg("info")}</button>
      <button class="icon-btn dl" title="${t("Scarica")}">${svg("download")}</button>
      <button class="icon-btn open" title="${t("Apri in una nuova scheda del browser")}">${svg("external")}</button>
      <button class="icon-btn close" title="${t("Chiudi")} (Esc)">${svg("close")}</button></div>
    <div class="ql-body"></div>
    <button class="ql-nav prev">${svg("back")}</button><button class="ql-nav next">${svg("forward")}</button>
  </div></dialog>`);
  document.body.append(dlg);
  const body = $(".ql-body", dlg);
  const zoomBar = $(".ql-zoom", dlg);
  let viewer = null;
  // Images go on a stage the viewer can zoom and pan.
  const stage = (url) => {
    const el = h(`<div class="ql-stage"><img alt=""${url ? ` src="${url}"` : ""}></div>`);
    body.append(el);
    const img = el.querySelector("img");
    viewer = imageViewer(el, img, (scale) => ($(".pct", zoomBar).textContent = `${Math.round(scale * 100)}%`));
    zoomBar.hidden = false;
    return img;
  };
  const show = async () => {
    const e = files[index];
    pane.selectPath(e.path);
    $(".ql-head b", dlg).textContent = e.name;
    $(".ql-tracks", dlg).hidden = true;
    $(".ql-stats-btn", dlg).hidden = !/^(video|audio)$/.test(previewKind(e));
    stopStats();
    $(".ql-head small", dlg).textContent = `${kindLabel(e)} · ${size(e.size)} · ${dateTime(e.mtime)} · ${index + 1}/${files.length}`;
    $(".prev", dlg).hidden = index === 0;
    $(".next", dlg).hidden = index === files.length - 1;
    const src = api.view(e.path);
    const kind = previewKind(e);
    viewer?.destroy();
    viewer = null;
    zoomBar.hidden = true;
    body.innerHTML = "";
    if (kind === "image" && isHeic(e.name)) {
      // Synology's thumbnail, if any, while the full photo decodes.
      const img = stage(e.thumb ? api.thumb(e.path, true) : "");
      if (!e.thumb) body.append(h(`<div class="ql-wait">${t("Caricamento…")}</div>`));
      try {
        const u = await heicURL(e, 4096);
        if (files[index] !== e) return;
        body.querySelector(".ql-wait")?.remove();
        img.src = u;
      } catch {
        if (files[index] === e && !e.thumb) nothing(e);
      }
    } else if (kind === "image") {
      const img = stage(src);
      // once: a path with "thumb" in it must not pass for the thumbnail's address
      let fallback = !!e.thumb;
      img.onerror = () => {
        if (fallback) {
          fallback = false;
          img.src = api.thumb(e.path, true);
        } else nothing(e);
      };
    } else if (kind === "video") {
      body.append(h(`<video src="${src}" controls autoplay></video>`));
      body.querySelector("video").onerror = () => nothing(e, t("Il browser non sa riprodurre questo formato."));
      mediaTracks(body.querySelector("video"));
      startStats();
    } else if (kind === "audio") {
      body.append(h(`<div style="text-align:center">${iconHTML(e, "keep").replace('class="gi', 'style="font-size:96px;display:block;margin-bottom:20px" class="gi')}<audio src="${src}" controls autoplay></audio></div>`));
      mediaTracks(body.querySelector("audio"));
      startStats();
    } else if (isBrowsable(e) && !pane.archive) {
      // like flea: what is inside, at a glance; Enter opens it as a folder
      body.append(h(`<div class="ql-wait">${t("Caricamento…")}</div>`));
      try {
        const data = await api.list(e.path);
        if (files[index] !== e) return;
        const rows = data.entries
          .map((x) => ({ ...x, path: e.path + "/" + x.name }))
          .sort((a, b) => (b.kind === "d") - (a.kind === "d") || a.name.localeCompare(b.name));
        const shown = rows.slice(0, 400);
        const tot = data.total || {};
        body.innerHTML = "";
        body.append(h(`<div class="ql-archive">
          <div class="sum">${iconHTML(e, "keep")}<div><b>${esc(e.name)}</b>
            <span>${esc(count(tot.files || 0, "file", "file", int))} · ${esc(count(tot.dirs || 0, "cartella", "cartelle", int))} · ${esc(t("{s} estratti", { s: size(tot.bytes || 0) }))}</span></div>
            <button class="btn primary enter">${svg("forward")} ${t("Apri come cartella")}</button></div>
          <ul>${shown.map((x) => `<li>${iconHTML(x)}<span class="n">${esc(x.name)}</span><span class="s">${x.kind === "d" ? "" : esc(size(x.size))}</span></li>`).join("")}</ul>
          ${rows.length > shown.length ? `<div class="more">${esc(t("e altri {n}", { n: int(rows.length - shown.length) }))}</div>` : ""}
        </div>`));
        $(".enter", body).onclick = () => {
          dlg.close();
          pane.go(e.path);
        };
      } catch (err) {
        if (files[index] === e) nothing(e, err.message);
      }
    } else if (kind === "pdf") {
      body.append(h(`<iframe src="${src}"></iframe>`));
    } else if (kind === "text" || e.size < 256 * 1024) {
      try {
        const r = await api.text(e.path);
        if (files[index] !== e) return;
        if (r.binary) return nothing(e);
        const pre = h(`<pre></pre>`);
        pre.textContent = r.text + (r.truncated ? `\n\n… ${t("(mostrati i primi 512 KB di {s})", { s: size(r.size) })}` : "");
        body.innerHTML = "";
        body.append(pre);
      } catch (err) {
        nothing(e, err.message);
      }
    } else nothing(e);
  };
  // the audio tracks of a film, where the browser tells them (not every browser does)
  const mediaTracks = (m) => {
    const box = $(".ql-tracks", dlg);
    box.hidden = true;
    box.innerHTML = "";
    m.addEventListener("loadedmetadata", () => {
      const tracks = m.audioTracks;
      if (!tracks || tracks.length < 2) return;
      const sel = h(`<select title="${t("Traccia audio")} (#)" aria-label="${t("Traccia audio")}"></select>`);
      for (let i = 0; i < tracks.length; i++) {
        const tr = tracks[i];
        sel.append(new Option([tr.language, tr.label].filter(Boolean).join(" · ") || t("Traccia {n}", { n: i + 1 }), i, false, tr.enabled));
      }
      sel.onchange = () => {
        for (let i = 0; i < tracks.length; i++) tracks[i].enabled = i === +sel.value;
      };
      box.append(sel);
      box.hidden = false;
    }, { once: true });
  };
  const media = () => body.querySelector("video, audio");
  // the technical details of a film or song (ⓘ or I): what ffmpeg on the NAS says of the
  // file, and what the player does now, every half second
  let statsOn = false;
  let statsTimer = 0;
  const described = new Map();
  const stopStats = () => {
    clearInterval(statsTimer);
    statsTimer = 0;
    body.querySelector(".ql-stats")?.remove();
  };
  const startStats = async () => {
    stopStats();
    const m = media();
    const e = files[index];
    if (!statsOn || !m) return;
    const box = h(`<div class="ql-stats" role="status"></div>`);
    body.append(box);
    if (!described.has(e.path)) described.set(e.path, api.media(e.path).catch(() => ({})));
    const info = await described.get(e.path);
    if (files[index] !== e || !box.isConnected) return;
    const n = (v, d = 0) => Number(v).toLocaleString(LOCALE, { maximumFractionDigits: d });
    const draw = () => {
      const rows = [];
      const add = (k, v) => v && rows.push(`<dt>${esc(k)}</dt><dd>${esc(v)}</dd>`);
      add(t("Formato"), e.name.split(".").pop().toUpperCase());
      if (m.tagName === "VIDEO") {
        const v = info.video || {};
        add(t("Video"), [v.codec, v.hdr].filter(Boolean).join(" · "));
        add(t("Risoluzione"), m.videoWidth ? `${m.videoWidth} × ${m.videoHeight}` : info.width && `${info.width} × ${info.height}`);
        add(t("Fotogrammi al secondo"), v.fps && n(v.fps, 3));
        const q = m.getVideoPlaybackQuality?.();
        if (q) add(t("Fotogrammi persi"), `${n(q.droppedVideoFrames)} / ${n(q.totalVideoFrames)}`);
      }
      const a = info.audio || {};
      add(t("Audio"), [a.codec, a.rate && `${n(a.rate / 1000, 1)} kHz`, a.channels].filter(Boolean).join(" · "));
      if (info.audioTracks > 1) add(t("Tracce audio"), n(info.audioTracks));
      if (info.subtitles) add(t("Sottotitoli"), n(info.subtitles));
      add(t("Bitrate"), info.bitrate && `${n(info.bitrate)} kb/s`);
      // how far ahead the browser has read
      let ahead = 0;
      for (let i = 0; i < m.buffered.length; i++) if (m.buffered.start(i) <= m.currentTime && m.currentTime <= m.buffered.end(i)) ahead = m.buffered.end(i) - m.currentTime;
      add(t("Buffer"), `${n(ahead, 1)} s`);
      add(t("Avanzamento"), `${shortDuration(m.currentTime * 1000)} / ${isFinite(m.duration) ? shortDuration(m.duration * 1000) : "—"}`);
      box.innerHTML = `<dl>${rows.join("")}</dl>`;
    };
    draw();
    statsTimer = setInterval(() => (box.isConnected ? draw() : stopStats()), 500);
  };
  const toggleStats = () => {
    statsOn = !statsOn;
    $(".ql-stats-btn", dlg).classList.toggle("on", statsOn);
    $(".ql-stats-btn", dlg).setAttribute("aria-pressed", String(statsOn));
    startStats();
  };
  /** The keys of a playing film or song: true when the key was one of them. */
  const mediaKey = (e) => {
    const m = media();
    if (!m || e.ctrlKey || e.altKey || e.metaKey || e.target.tagName === "SELECT") return false;
    const k = e.key.length === 1 ? e.key.toLowerCase() : e.key;
    const seek = (s) => (m.currentTime = Math.max(0, Math.min(m.duration || Infinity, m.currentTime + s)));
    if (k === " " || k === "k") m.paused ? m.play() : m.pause();
    else if (k === "m") m.muted = !m.muted;
    else if (k === "i") toggleStats();
    else if (k === "j") seek(-10);
    else if (k === "l") seek(10);
    else if (e.shiftKey && k === "ArrowLeft") seek(-5);
    else if (e.shiftKey && k === "ArrowRight") seek(5);
    else if (k === "f" && m.tagName === "VIDEO") document.fullscreenElement ? document.exitFullscreen() : m.requestFullscreen?.();
    else if (k === "#") {
      const sel = $(".ql-tracks select", dlg);
      if (!sel) return true;
      sel.value = String((+sel.value + 1) % sel.options.length);
      sel.onchange();
    } else return false;
    return true;
  };
  const nothing = (e, why) => {
    // a file left behind (its picture or its text failed late): the one shown now stays
    if (files[index] !== e) return;
    viewer?.destroy();
    viewer = null;
    zoomBar.hidden = true;
    body.innerHTML = `<div class="nopreview">${iconHTML(e, "keep")}<div>${esc(why || t("Nessuna anteprima per questo tipo di file"))}</div></div>`;
  };
  const move = (d) => {
    const n = index + d;
    if (n >= 0 && n < files.length) {
      index = n;
      show();
    }
  };
  $(".prev", dlg).onclick = () => move(-1);
  $(".next", dlg).onclick = () => move(1);
  $(".close", dlg).onclick = () => dlg.close();
  $(".ql-stats-btn", dlg).onclick = () => toggleStats();
  $(".zin", dlg).onclick = () => viewer?.zoomIn();
  $(".zout", dlg).onclick = () => viewer?.zoomOut();
  $(".zfit", dlg).onclick = () => viewer?.fit();
  $(".pct", dlg).onclick = () => viewer?.actual();
  $(".dl", dlg).onclick = () => onDownload([files[index]]);
  $(".open", dlg).onclick = () => open(api.view(files[index].path), "_blank");
  dlg.addEventListener("keydown", (e) => {
    e.stopPropagation();
    // ours, also while the player has the focus (its own would act twice)
    if (mediaKey(e)) e.preventDefault();
    else if (e.key === "ArrowRight" || e.key === "ArrowDown") move(1), e.preventDefault();
    else if (e.key === "ArrowLeft" || e.key === "ArrowUp") move(-1), e.preventDefault();
    else if (viewer && (e.key === "+" || e.key === "=")) viewer.zoomIn(), e.preventDefault();
    else if (viewer && (e.key === "-" || e.key === "_")) viewer.zoomOut(), e.preventDefault();
    else if (viewer && e.key === "0") viewer.fit(), e.preventDefault();
    else if (viewer && e.key === "1") viewer.actual(), e.preventDefault();
    else if (e.key === " " && !media()) dlg.close(), e.preventDefault();
  });
  dlg.addEventListener("click", (e) => {
    if (e.target === body || (e.target.classList.contains("ql-stage") && !e.target.classList.contains("pannable"))) dlg.close();
  });
  dlg.addEventListener("close", () => {
    stopStats();
    viewer?.destroy();
    body.innerHTML = "";
    dlg.remove();
    pane.focus();
  });
  dlg.showModal();
  show();
}
