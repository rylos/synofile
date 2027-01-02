// One file pane: a folder shown as a list or a grid, with its own history,
// selection, filter and search. A tab holds one pane, or two side by side.

import { cutNames } from "./midname.js";
import { api } from "./api.js";
import { prefs, save } from "./prefs.js";
import { t, count, LOCALE } from "./i18n.js";
import { esc, size, sizeParts, ezaDate, relative, dateTime, noDate, duration, shortDuration, modeString, collator, joinPath, parentOf, baseName, int, isDirLike } from "./format.js";
import { svg, iconHTML, glyph, colorClass, kindLabel, previewKind, shareGlyph, isDsmFolder } from "./icons.js";
import { pickIcon, renamer } from "./iconpick.js";
import { h, $, errorToast, toast, copyText, dialog, openMenu } from "./ui.js";
import { fuzzy, highlight } from "./fuzzy.js";
import { isHeic, HEIC_LIMIT, fillHeic } from "./heic.js";
import { rememberArchive } from "./archive.js";
import { isRemote } from "./conns.js";
import { matcher } from "./select.js";

// `min`: as narrow as a column gets in a narrow pane; the owner and the type are cut with "…",
// the others keep what they show
const COLS = {
  mode: { label: "Permessi", px: 92, min: 84, cls: "mono pm" },
  owner: { label: "Proprietario", px: 130, min: 48, cls: "own" },
  size: { label: "Dimensione", px: 84, min: 60, cls: "r sz" },
  mtime: { label: "Modificato", px: 128, min: 100, cls: "mono dt" },
  kind: { label: "Tipo", px: 130, min: 48, cls: "" },
  btime: { label: "Creato", px: 128, min: 100, cls: "mono dt" },
  atime: { label: "Ultimo accesso", px: 128, min: 100, cls: "mono dt" },
  res: { label: "Risoluzione", px: 100, min: 76, cls: "r mono rs" },
  dur: { label: "Durata", px: 72, min: 56, cls: "r mono rs" },
};
// when even those widths leave the name too little room, the columns go, in this order
const DROP = ["dur", "res", "atime", "btime", "kind", "mode", "owner", "mtime", "size"];
// the columns that ask the NAS about pictures, films and songs
const FACT_COLS = "res dur".split(" ");

// the room a column's title takes with the sort arrow, in the language of the page
const titleWidths = new Map();
function titleWidth(label) {
  if (!titleWidths.has(label)) {
    const probe = h(`<div class="list-head" style="position:fixed;visibility:hidden;width:max-content"><div>${t(label)}<span class="arrow">▼</span></div></div>`);
    document.body.append(probe);
    titleWidths.set(label, Math.ceil(probe.firstElementChild.getBoundingClientRect().width) + 1);
    probe.remove();
  }
  return titleWidths.get(label);
}

const isHidden = (e) => e.name.startsWith(".");

/**
 * The filter's own forms: "/expr/" a regular expression (bad: it does not compile), a
 * pattern with * or ? (*.mkv), "=1+2" a sum to work out (it filters nothing). null: fuzzy.
 */
export function filterForm(q) {
  if (q.startsWith("=")) return { calc: calc(q.slice(1)) };
  if (q.length > 2 && q.startsWith("/") && q.endsWith("/")) {
    try {
      const re = new RegExp(q.slice(1, -1), "i");
      return { match: (name) => {
        const m = re.exec(name);
        return m ? { score: 0, positions: Array.from({ length: m[0].length }, (_, k) => m.index + k) } : null;
      } };
    } catch {
      return { bad: true };
    }
  }
  if (/[*?]/.test(q)) {
    const test = matcher(q, false);
    return { match: (name) => (test(name) ? { score: 0, positions: [] } : null) };
  }
  return null;
}

/** A sum written in the filter: + − × ÷ % ^ and brackets, a comma or a dot for decimals; null if it is not one. */
export function calc(src) {
  const s = src.replace(/\s+/g, "").replace(/,/g, ".").replace(/[x×]/g, "*").replace(/÷/g, "/").replace(/−/g, "-");
  if (!s) return null;
  let i = 0;
  const num = () => {
    const m = /^\d*\.?\d+(e[+-]?\d+)?/i.exec(s.slice(i));
    if (!m) throw 0;
    i += m[0].length;
    return parseFloat(m[0]);
  };
  const atom = () => {
    if (s[i] === "-") return i++, -atom();
    if (s[i] === "+") return i++, atom();
    if (s[i] === "(") {
      i++;
      const v = sum();
      if (s[i++] !== ")") throw 0;
      return v;
    }
    return num();
  };
  const power = () => {
    const b = atom();
    if (s[i] === "^") return i++, b ** power();
    return b;
  };
  const product = () => {
    let v = power();
    while ("*/%".includes(s[i]) && s[i]) {
      const op = s[i++];
      const r = power();
      v = op === "*" ? v * r : op === "/" ? v / r : v % r;
    }
    return v;
  };
  const sum = () => {
    let v = product();
    while ((s[i] === "+" || s[i] === "-")) v = s[i++] === "+" ? v + product() : v - product();
    return v;
  };
  try {
    const v = sum();
    return i === s.length && isFinite(v) ? v : null;
  } catch {
    return null;
  }
}

// "Group by" in the details view: each item's group, as {key, label}; the keys sort the groups
const DAY = 86400;
const SIZE_GROUPS = [
  { max: 0, label: "Vuoti" },
  { max: 16 << 10, label: "Minuscoli (fino a 16 KB)" },
  { max: 1 << 20, label: "Piccoli (fino a 1 MB)" },
  { max: 128 << 20, label: "Medi (fino a 128 MB)" },
  { max: 1 << 30, label: "Grandi (fino a 1 GB)" },
  { max: 4 * 2 ** 30, label: "Enormi (fino a 4 GB)" },
  { max: Infinity, label: "Giganteschi (oltre 4 GB)" },
];
export const GROUPS = [
  { key: "kind", label: "Tipo" },
  { key: "date", label: "Data" },
  { key: "size", label: "Dimensione" },
  { key: "initial", label: "Iniziale" },
];
function groupOf(by, e) {
  if (by !== "initial" && by !== "date" && isDirLike(e)) return { key: "0", label: t("Cartelle") };
  if (by === "kind") return { key: "1" + kindLabel(e), label: kindLabel(e) };
  if (by === "size") {
    const i = SIZE_GROUPS.findIndex((g) => e.size <= g.max);
    return { key: "1" + i, label: t(SIZE_GROUPS[i].label) };
  }
  if (by === "date") {
    const start = new Date();
    start.setHours(0, 0, 0, 0);
    const today = start.getTime() / 1000;
    const week = today - ((start.getDay() + 6) % 7) * DAY;
    const month = new Date(start.getFullYear(), start.getMonth(), 1).getTime() / 1000;
    const year = new Date(start.getFullYear(), 0, 1).getTime() / 1000;
    const m = e.mtime;
    if (noDate(m)) return { key: "7", label: "-" };
    if (m >= today + DAY) return { key: "0", label: t("Nel futuro") };
    if (m >= today) return { key: "1", label: t("Oggi") };
    if (m >= today - DAY) return { key: "2", label: t("Ieri") };
    if (m >= week) return { key: "3", label: t("Questa settimana") };
    if (m >= month) return { key: "4", label: t("Questo mese") };
    if (m >= year) return { key: "5", label: t("Quest'anno") };
    const y = new Date(m * 1000).getFullYear();
    return { key: "6" + (9999 - y), label: String(y) };
  }
  // the initial, without accents; digits together, the rest under #
  const c = e.name.normalize("NFD").replace(/^[^\p{L}\p{N}]+/u, "").charAt(0).toUpperCase();
  if (/\p{N}/u.test(c)) return { key: "0", label: "0–9" };
  if (/\p{L}/u.test(c)) return { key: "1" + c, label: c };
  return { key: "2", label: "#" };
}
const isToday = (sec) => sec > 0 && new Date(sec * 1000).toDateString() === new Date().toDateString();
// pictures a grid draws from the original file, when the NAS has no thumbnail
const GRID_IMAGE_MAX = 8 * 1024 * 1024;
// on a remote server or a USB drive each one is read in full: small ones only
const GRID_IMAGE_MAX_SLOW = 2 * 1024 * 1024;
// the info panel waits for the selection to settle before reading the item
const INFO_DELAY = 120;
// [value, label]: the names of the algorithms are not translated
const SUM_ALGOS = "sha256 SHA-256|sha1 SHA-1|md5 MD5|xxh128 XXH128".split("|").map((x) => x.split(" "));
// the algorithm last chosen, for the next file
let sumAlgo = "sha256";

function checksumHTML() {
  return `<div class="checksum"><div class="sum-row"><span class="sum-k">${t("Checksum")}</span>
    <select class="input sum-algo" aria-label="${t("Algoritmo")}">${SUM_ALGOS.map(([v, l]) => `<option value="${v}"${v === sumAlgo ? " selected" : ""}>${l}</option>`).join("")}</select>
    <button class="btn small sum-go">${t("Calcola")}</button></div><div class="sum-out"></div></div>`;
}

// camera RAW files: not shown as pictures, but their EXIF is worth reading
const RAW_EXT = /\.(cr2|cr3|nef|nrw|arw|srf|sr2|dng|raf|orf|rw2|pef|srw|iiq|3fr|x3f)$/i;
const isMedia = (e) => ["image", "video", "audio"].includes(previewKind(e)) || RAW_EXT.test(e.name);
const num = (n, digits = 0) => n.toLocaleString(LOCALE, { maximumFractionDigits: digits });

/** The info panel's lines for a photo, a video or a song (route media). */
function mediaFacts(m) {
  const rows = [];
  const add = (label, value) => value && rows.push(`<dt>${label}</dt><dd>${value}</dd>`);
  if (m.width && m.height) {
    const mp = (m.width * m.height) / 1e6;
    add(t(m.duration ? "Risoluzione" : "Dimensioni"), `${int(m.width)} × ${int(m.height)}${!m.duration && mp >= 1 ? ` <span style="color:var(--faint)">(${num(mp, 1)} MP)</span>` : ""}`);
  }
  if (m.duration) add(t("Durata"), esc(duration(m.duration * 1000)));
  add(t("Titolo"), m.title && esc(m.title));
  add(t("Artista"), m.artist && esc(m.artist));
  add(t("Album"), m.album && esc(m.album));
  add(t("Traccia"), m.track && esc(m.track));
  if (m.video) add(t("Video"), esc([m.video.codec, m.video.fps && `${num(m.video.fps, 2)} fps`, m.video.hdr].filter(Boolean).join(" · ")));
  if (m.audio) {
    const tracks = m.audioTracks > 1 ? t("{n} tracce", { n: m.audioTracks }) : "";
    add(t("Audio"), esc([m.audio.codec, m.audio.rate && `${num(m.audio.rate / 1000, 1)} kHz`, m.audio.channels, tracks].filter(Boolean).join(" · ")));
  }
  if (m.subtitles) add(t("Sottotitoli"), int(m.subtitles));
  if (m.bitrate) add(t("Bitrate"), `${int(m.bitrate)} kb/s`);
  add(t("Fotocamera"), m.camera && esc(m.camera));
  add(t("Obiettivo"), m.lens && esc(m.lens));
  const shot = [
    m.aperture && `f/${num(m.aperture, 1)}`,
    m.exposure && (m.exposure < 1 ? `1/${Math.round(1 / m.exposure)} s` : `${num(m.exposure, 1)} s`),
    m.iso && `ISO ${int(m.iso)}`,
    m.focal && `${num(m.focal, 1)} mm${m.focal35 && Math.round(m.focal35) !== Math.round(m.focal) ? ` (${int(m.focal35)} mm eq.)` : ""}`,
  ].filter(Boolean);
  add(t("Scatto"), shot.length && esc(shot.join(" · ")));
  add(t("Data di ripresa"), m.taken && esc(m.taken));
  if (m.gps) {
    const [lat, lon] = m.gps;
    const url = `https://www.openstreetmap.org/?mlat=${lat}&mlon=${lon}#map=16/${lat}/${lon}`;
    add(t("Posizione"), `<a href="${url}" target="_blank" rel="noopener noreferrer">${lat}, ${lon}</a>`);
  }
  return rows.join("");
}

// the row height of the list: a CSS variable that changes with size and density
let rowCache = { key: "", height: 30 };

export class Pane {
  constructor(app, state = {}) {
    this.app = app;
    this.path = state.path || "/";
    this.view = state.view || prefs.view;
    this.sort = state.sort || { ...prefs.sort };
    this.back = [];
    this.fwd = [];
    this.entries = [];
    this.visible = [];
    this.sel = new Set();
    // checksums computed in the info panel, by path, size, date and algorithm
    this.sums = new Map();
    this.cursor = 0;
    this.cursorShown = false; // the cursor stays unseen on opening a folder, until moved
    this.anchor = 0;
    this.filter = "";
    // the room for the columns, measured with the pane (see measureRoom)
    this.listWidth = Infinity;
    this.searchMode = false;
    this.search = null; // {query, results, partial, controller}; flat: the flat view
    this.flat = false;
    // details view: the folders opened in place, path → their items (null while read)
    this.tree = new Map();
    this.depth = null; // path → level, for the items under an opened folder
    // details view: whether a folder shows anything, path → {has, gen, hidden}; an empty one
    // has no arrow. Counted in the background for the rows on screen; a reload asks again
    // but keeps the old answers meanwhile, so the arrows do not flicker
    this.kids = new Map();
    this.kidsGen = 0;
    this.kidsAsked = new Set();
    this.loading = false;
    this.error = null;
    this.writable = false;
    this.space = null;
    this.recycle = false;
    this.dirSizes = new Map();
    // pixels and lengths of media files, path → {mtime, width, height, duration}
    this.facts = new Map();
    // "group by": the groups' heads in the list ({key, label, at, n, closed}) and the ones closed
    this.heads = [];
    this.closedGroups = new Set();
    this.factsAsked = new Set();
    this.factsAbort = null;
    this.typeahead = { text: "", at: 0 };
    this.loadSeq = 0; // each load() takes a number: only the latest one shows
    this.infoTimer = 0;
    this.infoAbort = null;
    this.colCache = new Map(); // listings of the other columns, path → entries
    this.colSeq = 0;
    this.nextSeq = 0;
    this.nextTimer = 0;
    this.build();
  }

  get state() {
    return { path: this.path, view: this.view, sort: this.sort };
  }

  // ---------- DOM ----------
  build() {
    this.el = h(`<section class="pane">
      <div class="toolbar">
        <button class="icon-btn b-back" title="${t("Indietro")} (Alt+←)">${svg("back")}</button>
        <button class="icon-btn b-fwd" title="${t("Avanti")} (Alt+→)">${svg("forward")}</button>
        <button class="icon-btn b-up" title="${t("Cartella superiore")} (Backspace)">${svg("up")}</button>
        <button class="icon-btn b-refresh" title="${t("Aggiorna")} (F5)">${svg("refresh")}</button>
        <div class="crumbs" title="${t("Clic sullo spazio vuoto per scrivere un percorso")} (Ctrl+L)"></div>
        <label class="filter-box">${svg("filter")}<input type="text" spellcheck="false" placeholder="${t("Filtra")}"><span class="mode" role="button" aria-pressed="false" aria-label="${t("sottocartelle")}" title="${t("Cerca in tutte le sottocartelle: parole contenute nel nome, oppure *.mkv")} (Ctrl+F)">${svg("subdirs")}</span></label>
        <div class="seg views">
          <button data-v="list" title="${t("Elenco")} (Ctrl+1)">${svg("list")}</button>
          <button data-v="grid" title="${t("Griglia")} (Ctrl+2)">${svg("grid")}</button>
          <button data-v="columns" title="${t("Colonne")} (Ctrl+3)">${svg("columns")}</button>
          <button data-v="flat" title="${t("Vista piatta: tutti i file delle sottocartelle")} (Ctrl+Shift+F)">${svg("layers")}</button>
        </div>
        <button class="icon-btn b-hidden" title="${t("File nascosti")} (Ctrl+H)">${svg("eye")}</button>
        <button class="icon-btn b-split" title="${t("Doppio pannello")} (F3)">${svg("split")}</button>
        <button class="icon-btn b-info" title="${t("Pannello informazioni")} (Ctrl+I)">${svg("info")}</button>
        <div class="sep"></div>
        <button class="icon-btn b-new" title="${t("Nuovo")}">${svg("plus")}</button>
        <button class="icon-btn b-more" title="${t("Altro")}">${svg("more")}</button>
      </div>
      <div class="pane-main">
        <div class="view" tabindex="-1">
          <div class="mcols"></div>
          <div class="list-head"></div>
          <div class="scroller" tabindex="0"><div class="rows"></div></div>
          <div class="mnext"></div>
        </div>
        <aside class="info" hidden></aside>
      </div>
      <footer class="statusbar"></footer>
    </section>`);
    this.crumbsEl = $(".crumbs", this.el);
    this.filterInput = $(".filter-box input", this.el);
    this.headEl = $(".list-head", this.el);
    this.scroller = $(".scroller", this.el);
    this.rowsEl = $(".rows", this.el);
    this.infoEl = $(".info", this.el);
    this.viewEl = $(".view", this.el);
    this.mcolsEl = $(".mcols", this.el);
    this.mnextEl = $(".mnext", this.el);
    this.statusEl = $(".statusbar", this.el);

    $(".b-back", this.el).onclick = () => this.goBack();
    $(".b-fwd", this.el).onclick = () => this.goForward();
    $(".b-up", this.el).onclick = () => this.goUp();
    $(".b-refresh", this.el).onclick = () => this.reload();
    $(".b-hidden", this.el).onclick = () => this.app.toggleHidden();
    $(".b-split", this.el).onclick = () => this.app.toggleSplit();
    $(".b-info", this.el).onclick = () => this.app.toggleInfo();
    $(".b-new", this.el).onclick = (e) => this.app.newMenu(this, e.currentTarget);
    $(".b-more", this.el).onclick = (e) => this.app.moreMenu(this, e.currentTarget);
    this.el.querySelectorAll(".views button").forEach((b) => (b.onclick = () => {
      if (b.dataset.v === "flat") return this.setFlat(!this.flat);
      if (this.flat) this.setFlat(false);
      this.setView(b.dataset.v);
    }));
    $(".filter-box .mode", this.el).onclick = (e) => {
      e.preventDefault();
      this.setSearchMode(!this.searchMode);
      this.filterInput.focus();
    };
    this.filterInput.oninput = () => this.onFilterInput();
    this.filterInput.onkeydown = (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        this.clearFilter();
        this.focus();
      } else if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
        // the items the filter or the search shows, selected
        e.preventDefault();
        this.focus();
        this.selectAll();
      } else if (e.key === "Enter") {
        e.preventDefault();
        if (this.calcValue != null) {
          copyText(String(this.calcValue));
          toast(t("Copiato: {s}", { s: String(this.calcValue) }), { timeout: 1500 });
        } else if (this.searchMode) this.runSearch();
        else this.focus();
      } else if (e.key === "ArrowDown") {
        e.preventDefault();
        this.focus();
      }
      e.stopPropagation();
    };
    this.crumbsEl.addEventListener("click", (e) => {
      if (e.target === this.crumbsEl) this.editPath();
    });
    this.el.addEventListener("mousedown", () => this.app.activate(this), true);
    this.scroller.addEventListener("scroll", () => this.paint());
    new ResizeObserver(() => {
      this.measureRoom();
      // a column that comes or goes with the width: a new header too
      if (this.view === "list" && this.columns().map((c) => c.width).join(" ") !== this.template) this.renderHead();
      this.paint();
      if (this.view === "columns" && this.mnextEl) this.cutColumns(this.mnextEl, true);
    }).observe(this.scroller);
    new ResizeObserver(() => this.fitCrumbs()).observe(this.crumbsEl);
    this.bindColumnGrips();
    this.bindPointer();
    this.bindDrop();
  }

  focus() {
    this.scroller.focus({ preventScroll: true });
  }

  rowHeight() {
    const root = document.documentElement;
    const key = `${root.dataset.size}/${root.dataset.density}`;
    if (rowCache.key !== key) rowCache = { key, height: parseFloat(getComputedStyle(root).getPropertyValue("--row")) || 30 };
    return rowCache.height;
  }

  // ---------- navigation ----------
  async go(path, { push = true, select } = {}) {
    path = "/" + path.split("/").filter(Boolean).join("/");
    if (push && path !== this.path) {
      this.back.push(this.path);
      this.fwd = [];
    }
    const previous = this.path;
    this.path = path;
    if (prefs.perFolder) {
      // the folder's own view and sort, else the last ones used
      const own = prefs.folderViews[path];
      this.view = own?.view || prefs.view;
      this.sort = { ...(own?.sort || prefs.sort) };
    }
    this.flat = false;
    this.tree.clear();
    this.kids.clear();
    this.kidsGen++;
    this.factsAbort?.abort();
    this.factsAbort = null;
    this.factsAsked.clear();
    this.clearFilter(false);
    this.sel.clear();
    this.cursor = 0;
    this.cursorShown = false;
    this.scroller.scrollTop = 0;
    await this.load();
    // another folder was asked for meanwhile: its own go() finishes the job
    if (this.path !== path) return;
    // going up selects the folder we came from, as file managers do
    const want = select || (previous.startsWith(path + "/") ? path + "/" + previous.slice(path.length + 1).split("/")[0] : null);
    if (want) this.selectPath(want);
    this.app.paneChanged(this);
    this.app.followLock(this, previous, path);
  }

  goBack() {
    if (!this.back.length) return;
    this.fwd.push(this.path);
    this.go(this.back.pop(), { push: false });
  }

  goForward() {
    if (!this.fwd.length) return;
    this.back.push(this.path);
    this.go(this.fwd.pop(), { push: false });
  }

  goUp() {
    if (this.path === "/") return;
    this.go(parentOf(this.path));
  }

  async reload() {
    this.kidsGen++;
    this.factsAsked.clear();
    this.colCache.clear();
    this.colKey = null;
    const keep = new Set(this.sel);
    const cursorPath = this.visible[this.cursor]?.path;
    const path = this.path;
    const seq = this.loadSeq + 1;
    await this.load();
    // the pane went elsewhere (or was reloaded again) meanwhile: the old selection is not for it
    if (seq !== this.loadSeq || path !== this.path) return;
    if (this.flat) await this.runFlat();
    await this.reloadTree();
    if (seq !== this.loadSeq || path !== this.path) return;
    const shown = new Set(this.visible.map((e) => e.path));
    this.sel = new Set([...keep].filter((p) => shown.has(p)));
    const i = this.visible.findIndex((e) => e.path === cursorPath);
    if (i >= 0) this.cursor = i;
    this.render();
  }

  async load() {
    // A→B→A: only the latest load may show, even for the same path
    const seq = ++this.loadSeq;
    const stale = () => seq !== this.loadSeq;
    this.loading = true;
    this.error = null;
    this.renderChrome();
    try {
      if (this.path === "/") {
        const shares = await this.app.freshShares();
        if (stale()) return;
        this.entries = shares.map((s) => ({
          name: s.name, kind: "d", size: 0, mtime: 0, mode: 0o755, path: "/" + s.name, share: s,
        }));
        this.writable = false;
        this.space = null;
        this.archive = null;
        this.remote = null;
      } else {
        const data = await api.list(this.path);
        if (stale()) return;
        this.entries = data.entries.map((e) => ({ ...e, path: joinPath(this.path, e.name) }));
        this.cacheColumn(this.path, this.entries);
        // the shares of an SMB server: like shared folders, not to be moved
        if (data.remote?.top) this.entries.forEach((e) => (e.share = { name: e.name, remote: true }));
        this.remote = data.remote || null;
        this.writable = data.writable;
        this.space = data.space;
        this.recycle = data.recycle;
        this.archive = null;
        if (data.inner !== undefined) {
          const root = data.inner ? this.path.slice(0, this.path.length - data.inner.length - 1) : this.path;
          rememberArchive(root);
          this.archive = { root, inner: data.inner };
        }
      }
    } catch (e) {
      if (stale()) return;
      this.entries = [];
      this.error = e.message;
    } finally {
      if (!stale()) {
        this.loading = false;
        this.refilter();
        this.render();
      }
    }
  }

  // ---------- sorting, filtering ----------
  /** How the details view of this folder is grouped, or "" when it is not. */
  groupBy() {
    return this.view === "list" && !this.search && !this.flat ? prefs.groups?.[this.path] || "" : "";
  }

  setGroupBy(by) {
    const groups = { ...prefs.groups };
    if (by) groups[this.path] = by;
    else delete groups[this.path];
    save({ groups });
  }

  toggleGroup(key) {
    const k = this.path + "\n" + key;
    if (this.closedGroups.has(k)) this.closedGroups.delete(k);
    else this.closedGroups.add(k);
    const cur = this.visible[this.cursor]?.path;
    this.refilter();
    const i = this.visible.findIndex((e) => e.path === cur);
    this.cursor = i >= 0 ? i : Math.min(this.cursor, Math.max(0, this.visible.length - 1));
    this.render();
  }

  /** Where row i starts, with the groups' heads above it. */
  rowTop(i) {
    let k = 0;
    while (k < this.heads.length && this.heads[k].at <= i) k++;
    return (i + k) * this.rowHeight();
  }

  /** The item at height y of the list (a head counts as the item after it). */
  rowAt(y) {
    const r = Math.floor(y / this.rowHeight());
    let k = 0;
    while (k < this.heads.length && this.heads[k].at + k <= r) k++;
    return Math.max(0, r - k);
  }

  refilter() {
    this.heads = [];
    const src = this.search ? this.search.results : this.entries;
    let list = prefs.showHidden ? src : src.filter((e) => !isHidden(e));
    const query = this.filter.trim();
    const form = query && !this.searchMode ? filterForm(query) : null;
    const match = form?.match || ((name) => fuzzy(query, name));
    const tree = this.treeOn() && this.tree.size > 0;
    this.depth = null;
    this.matches = new Map();
    if (query && this.searchMode) {
      // search results: mark the words the NAS matched
      const words = query.toLowerCase().split(/\s+/).filter((w) => w && !/[*?]/.test(w));
      for (const e of list) {
        const lower = e.name.toLowerCase();
        const positions = [];
        for (const w of words) {
          const at = lower.indexOf(w);
          if (at >= 0) for (let k = 0; k < w.length; k++) positions.push(at + k);
        }
        if (positions.length) this.matches.set(e.path, { positions });
      }
    } else if (query && !(form?.calc !== undefined || form?.bad)) {
      // the filter: fuzzy, as you type, ranked by relevance (or the filter's own forms)
      for (const e of list) {
        const m = match(e.name);
        if (m) this.matches.set(e.path, m);
      }
      // with folders opened, a folder stays when something inside it matches
      if (!tree) list = list.filter((e) => this.matches.has(e.path));
      if (!tree && !form && this.sort.key === "name" && this.sort.dir === 1) {
        // a click on a column header sorts the usual way instead
        this.visible = [...list].sort((a, b) => this.matches.get(b.path).score - this.matches.get(a.path).score || collator.compare(a.name, b.name));
        if (this.cursor >= this.visible.length) this.cursor = Math.max(0, this.visible.length - 1);
        return;
      }
    }
    const { key, dir } = this.sort;
    const sizeOf = (e) => (isDirLike(e) ? this.dirSizes.get(e.path)?.bytes ?? -1 : e.size);
    const cmp = {
      name: (a, b) => collator.compare(a.name, b.name),
      size: (a, b) => sizeOf(a) - sizeOf(b) || collator.compare(a.name, b.name),
      mtime: (a, b) => a.mtime - b.mtime || collator.compare(a.name, b.name),
      btime: (a, b) => (a.btime || 0) - (b.btime || 0) || collator.compare(a.name, b.name),
      atime: (a, b) => (a.atime || 0) - (b.atime || 0) || collator.compare(a.name, b.name),
      res: (a, b) => this.pixels(a) - this.pixels(b) || collator.compare(a.name, b.name),
      dur: (a, b) => (this.fact(a)?.duration || 0) - (this.fact(b)?.duration || 0) || collator.compare(a.name, b.name),
      kind: (a, b) => collator.compare(kindLabel(a), kindLabel(b)) || collator.compare(a.name, b.name),
      mode: (a, b) => a.mode - b.mode || collator.compare(a.name, b.name),
      owner: (a, b) => collator.compare(a.owner || "", b.owner || "") || collator.compare(a.group || "", b.group || "") || collator.compare(a.name, b.name),
      dir: (a, b) => collator.compare(a.dir || "", b.dir || "") || collator.compare(a.name, b.name),
    }[key] || ((a, b) => collator.compare(a.name, b.name));
    const sorted = (items) => [...items].sort((a, b) => {
      if (prefs.foldersFirst) {
        const d = (isDirLike(b) ? 1 : 0) - (isDirLike(a) ? 1 : 0);
        if (d) return d;
      }
      if (prefs.hiddenLast) {
        const d = (isHidden(a) ? 1 : 0) - (isHidden(b) ? 1 : 0);
        if (d) return d;
      }
      return cmp(a, b) * dir;
    });
    list = sorted(list);
    const by = this.groupBy();
    if (by) {
      // the groups in their order, the sort as it is inside each
      const g = new Map(list.map((e) => [e, groupOf(by, e)]));
      list = list.sort((a, b) => collator.compare(g.get(a).key, g.get(b).key));
    }
    let depthOf = null;
    if (tree) {
      // each opened folder's items right under it, one level further in
      const fuzzyFilter = query && !this.searchMode && !(form?.calc !== undefined || form?.bad);
      const depth = new Map();
      const out = [];
      const walk = (items, d) => {
        for (const e of items) {
          const start = out.length;
          out.push(e);
          if (d) depth.set(e.path, d);
          const kids = isDirLike(e) ? this.tree.get(e.path) : undefined;
          if (Array.isArray(kids)) {
            const shown = prefs.showHidden ? kids : kids.filter((k) => !isHidden(k));
            if (fuzzyFilter) for (const k of shown) {
              const m = match(k.name);
              if (m) this.matches.set(k.path, m);
            }
            walk(sorted(shown), d + 1);
          }
          if (fuzzyFilter && !this.matches.has(e.path) && out.length === start + 1) {
            out.length = start;
            depth.delete(e.path);
          }
        }
      };
      walk(list, 0);
      list = out;
      this.depth = depth;
      depthOf = depth;
    }
    if (by) {
      // a head before each group (what is inside an opened folder stays in its folder's);
      // a closed group keeps its head, its items are left out
      const out = [];
      let head = null;
      for (const e of list) {
        if (!depthOf?.get(e.path)) {
          const g = groupOf(by, e);
          if (g.key !== head?.key) {
            head = { ...g, at: out.length, n: 0, closed: this.closedGroups.has(this.path + "\n" + g.key) };
            this.heads.push(head);
          }
          head.n++;
        }
        if (!head.closed) out.push(e);
      }
      list = out;
    }
    this.visible = list;
    if (this.cursor >= list.length) this.cursor = Math.max(0, list.length - 1);
  }

  setSort(key) {
    if (this.sort.key === key) this.sort.dir = -this.sort.dir;
    else this.sort = { key, dir: key === "mtime" || key === "size" ? -1 : 1 };
    this.app.rememberSort(this.sort, this);
    const cur = this.visible[this.cursor]?.path;
    this.refilter();
    const i = this.visible.findIndex((e) => e.path === cur);
    if (i >= 0) this.cursor = i;
    this.render();
  }

  setView(view) {
    if (view === "columns" && this.flat) this.setFlat(false);
    const cur = this.visible[this.cursor]?.path;
    this.view = view;
    // the opened folders show in the details view only
    if (this.tree.size) {
      this.refilter();
      const i = this.visible.findIndex((e) => e.path === cur);
      this.cursor = i >= 0 ? i : Math.min(this.cursor, Math.max(0, this.visible.length - 1));
    }
    $(".empty-state", this.el)?.remove();
    this.app.rememberView(view, this);
    this.render();
    this.ensureVisible();
  }

  /** The filter box says what its text is: a regular expression that does not work, a sum's result. */
  filterState() {
    const q = this.filterInput.value.trim();
    const form = q && !this.searchMode ? filterForm(q) : null;
    const box = $(".filter-box", this.el);
    box.classList.toggle("bad", !!form?.bad);
    let out = $(".calc", box);
    const shown = form && "calc" in form;
    if (shown && !out) {
      out = h(`<span class="calc" title="${t("Invio copia il risultato")}"></span>`);
      this.filterInput.after(out);
    }
    if (shown) out.textContent = form.calc === null ? "= …" : "= " + form.calc.toLocaleString(LOCALE, { maximumFractionDigits: 10 });
    else out?.remove();
    this.calcValue = shown ? form.calc : null;
  }

  onFilterInput() {
    this.filterState();
    this.filter = this.filterInput.value;
    if (this.searchMode) {
      clearTimeout(this.searchTimer);
      this.searchTimer = setTimeout(() => this.runSearch(), 220);
      return;
    }
    this.refilter();
    this.cursor = 0;
    this.sel.clear();
    this.render();
  }

  // ---------- folders opened in place (details view) ----------
  treeOn() {
    return prefs.expandFolders !== false && this.view === "list" && !this.search;
  }

  canOpen(e) {
    return !!e && this.treeOn() && isDirLike(e);
  }

  /** Redraws after the tree changed, the cursor staying on its item (or on `at`). */
  retree(at) {
    const cur = at || this.visible[this.cursor]?.path;
    this.refilter();
    const i = this.visible.findIndex((e) => e.path === cur);
    if (i >= 0) this.cursor = i;
    if (this.sel.size) {
      const shown = new Set(this.visible.map((e) => e.path));
      this.sel = new Set([...this.sel].filter((p) => shown.has(p)));
    }
    this.render();
    this.ensureVisible();
    this.app.selectionChanged(this);
  }

  /** Opens or closes a folder in place; its items are read the first time. */
  async toggleOpen(e, on = !this.tree.has(e.path)) {
    if (!this.canOpen(e)) return;
    if (!on) {
      if (!this.tree.has(e.path)) return;
      // closed with everything under it: nothing hidden stays selected or under the cursor
      const under = e.path + "/";
      for (const p of [...this.tree.keys()]) if (p === e.path || p.startsWith(under)) this.tree.delete(p);
      const cur = this.visible[this.cursor]?.path || "";
      return this.retree(cur.startsWith(under) ? e.path : cur);
    }
    if (this.tree.has(e.path)) return;
    this.tree.set(e.path, null);
    this.paint(true);
    try {
      const data = await api.list(e.path);
      if (!this.tree.has(e.path)) return;
      this.tree.set(e.path, data.entries.map((x) => ({ ...x, path: joinPath(e.path, x.name) })));
    } catch (err) {
      this.tree.delete(e.path);
      errorToast(err);
    }
    this.retree();
  }

  /** On reload: every opened folder is read again; one that is gone closes. */
  async reloadTree() {
    if (!this.tree.size) return;
    const paths = [...this.tree.keys()];
    const seq = this.loadSeq;
    const lists = await Promise.all(paths.map((p) => api.list(p).then((d) => d.entries, () => null)));
    // another folder was opened meanwhile: these are not its folders
    if (seq !== this.loadSeq) return;
    paths.forEach((p, k) => {
      if (lists[k]) this.tree.set(p, lists[k].map((x) => ({ ...x, path: joinPath(p, x.name) })));
      else this.tree.delete(p);
    });
    this.refilter();
  }

  /** Right: opens the folder, or goes into it; left: closes it, or goes to the one it is in. */
  treeKey(right) {
    const e = this.visible[this.cursor];
    if (!this.treeOn() || !e) return false;
    const open = Array.isArray(this.tree.get(e.path));
    if (right) {
      if (!isDirLike(e)) return false;
      if (!this.tree.has(e.path)) this.toggleOpen(e, true);
      else if (open && this.depthOf(this.visible[this.cursor + 1]) > this.depthOf(e)) this.moveCursor(this.cursor + 1);
      return true;
    }
    if (this.tree.has(e.path)) {
      this.toggleOpen(e, false);
      return true;
    }
    if (!this.depthOf(e)) return false;
    const up = this.visible.findIndex((x) => x.path === parentOf(e.path));
    if (up >= 0) this.moveCursor(up);
    return true;
  }

  /** After renames ([old path, new name], in the order done): the opened folders and the
   * selection follow the new paths, those under a renamed folder too. */
  renamedPaths(done) {
    const move = renamer(done);
    if (this.tree.size) this.tree = new Map([...this.tree].map(([p, v]) => [move(p), v]));
    this.sel = new Set([...this.sel].map(move));
  }

  depthOf(e) {
    return (e && this.depth?.get(e.path)) || 0;
  }

  /** The items listed, less those inside a folder that is listed too: its copy carries them already. */
  outermost(list) {
    if (!this.depth?.size) return list;
    const dirs = new Set(list.filter(isDirLike).map((e) => e.path));
    return list.filter((e) => {
      for (let p = parentOf(e.path); p !== "/"; p = parentOf(p)) if (dirs.has(p)) return false;
      return true;
    });
  }

  /** Every file under this folder in one list, with the folder each is in (the flat view). */
  setFlat(on) {
    if (on && (this.path === "/" || this.archive || isRemote(this.path))) {
      toast(t("La vista piatta funziona nelle cartelle del NAS"));
      on = false;
    }
    if (on === this.flat) return;
    this.flat = on;
    // the columns view has no room for the folder of each file
    if (on && this.view === "columns") {
      this.view = "list";
      this.app.rememberView("list", this);
    }
    this.searchMode = false;
    $(".filter-box .mode", this.el).classList.remove("on");
    $(".filter-box .mode", this.el).setAttribute("aria-pressed", "false");
    this.filterInput.placeholder = t("Filtra");
    this.search?.controller?.abort();
    this.search = null;
    this.sel.clear();
    this.cursor = 0;
    if (on) this.runFlat();
    else {
      this.refilter();
      this.render();
    }
    this.app.paneChanged(this);
  }

  async runFlat() {
    this.search?.controller?.abort();
    const controller = new AbortController();
    const flat = { flat: true, query: "", results: [], partial: false, controller, running: true };
    this.search = flat;
    this.loading = true;
    this.refilter();
    this.render();
    try {
      const r = await api.search(this.path, "*", controller.signal, { files: 1, limit: 50000, budget: 40 });
      if (this.search !== flat) return;
      flat.results = r.hits.map((hit) => {
        const dir = hit.dir ? joinPath(this.path, hit.dir) : this.path;
        return { ...hit, dir: hit.dir || ".", path: joinPath(dir, hit.name) };
      });
      flat.partial = r.partial;
      flat.scanned = r.scanned;
    } catch (e) {
      if (e.name !== "AbortError") errorToast(e);
    } finally {
      if (this.search === flat) {
        flat.running = false;
        this.loading = false;
        this.refilter();
        this.render();
      }
    }
  }

  setSearchMode(on) {
    if (on) this.flat = false;
    if (on && isRemote(this.path)) {
      toast(t("Sulle connessioni remote c'è solo il filtro della cartella"));
      on = false;
    }
    this.searchMode = on;
    const mode = $(".filter-box .mode", this.el);
    mode.classList.toggle("on", on);
    mode.setAttribute("aria-pressed", String(on));
    this.filterInput.placeholder = on ? t("Cerca in {p}", { p: baseName(this.path) || t("tutte le cartelle") }) : t("Filtra");
    if (!on) {
      this.advanced = null;
      this.search?.controller?.abort();
      this.search = null;
    }
    this.onFilterInput();
  }

  /** The advanced search: its dialog's values `o`, the route's parameters `extra`. */
  advancedSearch(o, extra) {
    this.filterInput.value = o.name;
    this.filter = o.name;
    if (!this.searchMode) this.setSearchMode(true);
    clearTimeout(this.searchTimer);
    this.advanced = { o, extra };
    this.runSearch();
  }

  async runSearch() {
    const q = this.filter.trim();
    this.search?.controller?.abort();
    if ((!q && !this.advanced) || this.path === "/") {
      this.search = null;
      this.refilter();
      this.render();
      return;
    }
    const controller = new AbortController();
    this.search = { query: q, results: [], partial: false, controller, running: true };
    this.loading = true;
    this.render();
    try {
      const r = await api.search(this.path, q, controller.signal, this.advanced ? { ...this.advanced.extra, q } : {});
      if (this.search?.controller !== controller) return;
      this.search.results = r.hits.map((hit) => {
        const dir = hit.dir ? joinPath(this.path, hit.dir) : this.path;
        return { ...hit, dir: hit.dir || ".", path: joinPath(dir, hit.name) };
      });
      this.search.partial = r.partial;
      this.search.scanned = r.scanned;
    } catch (e) {
      if (e.name !== "AbortError") errorToast(e);
    } finally {
      if (this.search?.controller === controller) {
        this.search.running = false;
        this.loading = false;
        this.cursor = 0;
        this.refilter();
        this.render();
      }
    }
  }

  clearFilter(render = true) {
    // the flat view: the filter goes first, the view at the next Escape
    if (this.flat && this.filter && render) {
      this.filterInput.value = "";
      this.filterState();
      this.filter = "";
      this.refilter();
      this.render();
      return;
    }
    if (this.flat && render) return this.setFlat(false);
    this.filterInput.value = "";
    this.filterState();
    this.filter = "";
    this.advanced = null;
    this.search?.controller?.abort();
    this.search = null;
    if (this.searchMode) {
      this.searchMode = false;
      $(".filter-box .mode", this.el).classList.remove("on");
      $(".filter-box .mode", this.el).setAttribute("aria-pressed", "false");
      this.filterInput.placeholder = t("Filtra");
    }
    if (render) {
      this.refilter();
      this.render();
    }
  }

  // ---------- selection ----------
  selected() {
    const list = this.outermost(this.visible.filter((e) => this.sel.has(e.path)));
    if (list.length) return list;
    const cur = this.visible[this.cursor];
    return cur && this.sel.size === 0 && this.cursorShown ? [cur] : [];
  }

  /** What an action applies to: the selection, or the item under the cursor. */
  targets() {
    const list = this.outermost(this.visible.filter((e) => this.sel.has(e.path)));
    if (list.length) return list;
    const cur = this.visible[this.cursor];
    return cur ? [cur] : [];
  }

  selectPath(path) {
    const i = this.visible.findIndex((e) => e.path === path);
    if (i < 0) return;
    this.cursor = this.anchor = i;
    this.sel = new Set([path]);
    this.render();
    this.ensureVisible();
  }

  selectAll() {
    this.sel = new Set(this.visible.map((e) => e.path));
    this.render();
  }

  invertSelection() {
    this.sel = new Set(this.visible.filter((e) => !this.sel.has(e.path)).map((e) => e.path));
    this.render();
  }

  /** Where Shift extends the selection from: an item, not a row, as the list changes under
   * it. One that is no longer in the list leaves its place to the cursor. */
  get anchor() {
    if (this.anchorPath !== undefined) {
      if (this.visible[this.anchorRow]?.path === this.anchorPath) return this.anchorRow;
      const i = this.visible.findIndex((e) => e.path === this.anchorPath);
      if (i >= 0) return (this.anchorRow = i);
    }
    return Math.max(0, Math.min(this.cursor, this.visible.length - 1));
  }

  set anchor(i) {
    this.anchorRow = i;
    this.anchorPath = this.visible?.[i]?.path;
  }

  moveCursor(to, { extend = false, toggle = false } = {}) {
    if (!this.visible.length) return;
    to = Math.max(0, Math.min(this.visible.length - 1, to));
    // before the cursor moves: it may stand for the anchor, which then holds
    const from = this.anchor;
    this.cursor = to;
    this.cursorShown = true;
    if (extend) {
      this.anchor = from;
      const [a, b] = [Math.min(from, to), Math.max(from, to)];
      this.sel = new Set(this.visible.slice(a, b + 1).map((e) => e.path));
    } else if (!toggle) {
      this.anchor = to;
      this.sel = new Set([this.visible[to].path]);
    }
    this.paint();
    this.ensureVisible();
    this.renderStatus();
    this.app.selectionChanged(this);
  }

  toggleAtCursor() {
    const e = this.visible[this.cursor];
    if (!e) return;
    if (this.sel.has(e.path)) this.sel.delete(e.path);
    else this.sel.add(e.path);
    this.paint();
    this.renderStatus();
    this.app.selectionChanged(this);
  }

  pageSize() {
    const rh = this.view === "grid" ? this.tileH : this.rowHeight();
    return Math.max(1, Math.floor(this.scroller.clientHeight / rh) - 1) * (this.view === "grid" ? this.perRow : 1);
  }

  ensureVisible() {
    const i = this.cursor;
    let top;
    let hgt;
    if (this.view === "grid") {
      top = Math.floor(i / this.perRow) * this.tileH;
      hgt = this.tileH;
    } else {
      hgt = this.rowHeight();
      top = this.rowTop(i);
    }
    const s = this.scroller;
    if (top < s.scrollTop) s.scrollTop = top;
    else if (top + hgt > s.scrollTop + s.clientHeight) s.scrollTop = top + hgt - s.clientHeight;
  }

  /** Type to jump: the next name that starts with what was typed. */
  typeAhead(ch) {
    const now = Date.now();
    this.typeahead.text = now - this.typeahead.at > 900 ? ch : this.typeahead.text + ch;
    this.typeahead.at = now;
    const q = this.typeahead.text.toLowerCase();
    const n = this.visible.length;
    const start = this.typeahead.text.length === 1 ? this.cursor + 1 : this.cursor;
    for (let k = 0; k < n; k++) {
      const i = (start + k) % n;
      if (this.visible[i].name.toLowerCase().startsWith(q)) return this.moveCursor(i);
    }
  }

  // ---------- rendering ----------
  render() {
    this.renderChrome();
    this.renderHead();
    this.paint(true);
    this.renderStatus();
    this.renderInfo();
    this.renderColumns();
  }

  renderChrome() {
    $(".b-back", this.el).disabled = !this.back.length;
    $(".b-fwd", this.el).disabled = !this.fwd.length;
    $(".b-up", this.el).disabled = this.path === "/";
    // the flat view lights its own button, over the view it lists in
    this.el.querySelectorAll(".views button").forEach((b) => b.classList.toggle("on", this.flat ? b.dataset.v === "flat" : b.dataset.v === this.view));
    $('.views [data-v="flat"]', this.el).disabled = this.path === "/" || !!this.archive || isRemote(this.path);
    const hb = $(".b-hidden", this.el);
    hb.classList.toggle("on", prefs.showHidden);
    hb.innerHTML = svg(prefs.showHidden ? "eye" : "eyeOff");
    $(".b-info", this.el).classList.toggle("on", prefs.info);
    $(".b-split", this.el).classList.toggle("on", this.app.isSplit());
    if (!this.editingPath) this.renderCrumbs();
    let bar = $(".loading-bar", this.el);
    if (this.loading && !bar) $(".view", this.el).append(h(`<div class="loading-bar"></div>`));
    if (!this.loading && bar) bar.remove();
  }

  renderCrumbs() {
    const parts = this.path.split("/").filter(Boolean);
    let html = `<button class="crumb" data-path="/"><i class="gi keep">${shareGlyph("homes")}</i>${t("NAS")}</button>`;
    let acc = "";
    if (isRemote(this.path)) {
      // a connection starts its own trail, under its name
      acc = "/" + parts.shift();
      html = `<button class="crumb" data-path="${esc(acc)}"><i class="gi keep">${svg("server")}</i><span>${esc(this.app.connName(acc))}</span></button>`;
    }
    for (const p of parts) {
      acc += "/" + p;
      html += `<span class="crumb-sep">${svg("chev")}</span><button class="crumb" data-path="${esc(acc)}"><span>${esc(p)}</span></button>`;
    }
    this.crumbsEl.innerHTML = `<button class="crumb-more" hidden>…</button>` + html;
    $(".crumb-more", this.crumbsEl).onclick = (e) => {
      const r = e.currentTarget.getBoundingClientRect();
      // the folders that had no room, the nearest first
      const away = [...this.crumbsEl.querySelectorAll(".crumb[hidden]")].reverse();
      openMenu(r.left, r.bottom + 4, away.map((b) => ({ label: b.lastChild.textContent, action: () => (this.go(b.dataset.path), this.focus()) })));
    };
    this.crumbsEl.querySelectorAll(".crumb").forEach((b) => {
      b.onclick = () => {
        this.go(b.dataset.path);
        // the crumbs are drawn again and the one clicked goes with them: the keys go to the list
        this.focus();
      };
      this.app.makeDropTarget(b, () => b.dataset.path);
    });
    this.fitCrumbs();
  }

  /** A path too long for its bar: the first folders go behind "…", the current one is always shown, cut if it must. */
  fitCrumbs() {
    const el = this.crumbsEl;
    const more = $(".crumb-more", el);
    if (!more || !el.clientWidth) return;
    const crumbs = [...el.querySelectorAll(".crumb")];
    const last = crumbs.pop();
    if (!last) return;
    const seps = [...el.querySelectorAll(".crumb-sep")];
    for (const x of [...crumbs, ...seps]) x.hidden = false;
    more.hidden = true;
    el.classList.remove("tight");
    last.removeAttribute("title");
    for (let i = 0; i < crumbs.length && el.scrollWidth > el.clientWidth; i++) {
      more.hidden = false;
      crumbs[i].hidden = true;
      if (seps[i]) seps[i].hidden = true;
    }
    if (el.scrollWidth > el.clientWidth) {
      el.classList.add("tight");
      last.title = last.lastChild.textContent;
    }
  }

  editPath() {
    this.editingPath = true;
    const input = h(`<input class="path-input" spellcheck="false" value="${esc(this.path)}">`);
    this.crumbsEl.replaceWith(input);
    input.focus();
    input.select();
    const done = (go) => {
      if (!this.editingPath) return;
      this.editingPath = false;
      input.replaceWith(this.crumbsEl);
      this.renderCrumbs();
      // \\server\share, smb://, sftp://, /volume1/share…: the app knows where they go
      // (the keyboard goes back to the files: the field it was in is gone)
      if (go) this.focus();
      if (go && input.value.trim()) this.app.goAddress(input.value.trim(), this);
    };
    input.onkeydown = (e) => {
      e.stopPropagation();
      if (e.key === "Enter") done(true);
      if (e.key === "Escape") done(false), this.focus();
    };
    input.onblur = () => done(false);
  }

  columns() {
    if (this.view === "columns") return [{ key: "name", label: "Nome", width: "minmax(0, 1fr)" }];
    // with the folder column the name gives up some room first
    const cols = [{ key: "name", label: "Nome", width: this.search ? "minmax(120px, 1fr)" : "minmax(160px, 1fr)" }];
    if (this.search) cols.push({ key: "dir", label: "Cartella", width: "minmax(70px, .6fr)", cls: "" });
    const extra = [];
    for (const [key, c] of Object.entries(COLS)) {
      if (!prefs.columns[key]) continue;
      const usual = Math.max(key === "mtime" && prefs.fullDates ? 164 : c.px, titleWidth(c.label));
      const px = this.colDrag?.key === key ? this.colDrag.px : Number(prefs.colWidths[key]) || usual;
      // in a narrow pane the columns shrink down to `min` before the name goes under its own
      const min = key === "mtime" && prefs.fullDates ? 150 : c.min;
      extra.push({ key, ...c, min, width: `minmax(${min}px, ${Math.max(min, px)}px)` });
    }
    // then they go, one by one (see DROP)
    const room = this.listWidth - cols.reduce((a, c) => a + parseInt(c.width.match(/\d+/)[0]) + 12, 0);
    const need = () => extra.reduce((a, c) => a + c.min + 12, 0);
    for (const key of DROP) {
      if (need() <= room) break;
      const i = extra.findIndex((c) => c.key === key);
      if (i >= 0) extra.splice(i, 1);
    }
    return cols.concat(extra);
  }

  /** The room inside the rows, for the columns: the list's width less the strips and the rows' padding. */
  measureRoom() {
    const w = this.scroller.clientWidth;
    const strip = parseFloat(getComputedStyle(this.viewEl).getPropertyValue("--strip")) || 0;
    this.listWidth = w ? w - 2 * strip - 2 * 13 : Infinity;
  }

  /** The columns' widths by dragging the edge before each one in the header; a double click gives back the usual one. */
  bindColumnGrips() {
    const head = this.headEl;
    head.addEventListener("pointerdown", (ev) => {
      const grip = ev.target.closest(".col-grip");
      if (!grip || ev.button || this.colDrag) return;
      ev.preventDefault();
      const key = grip.dataset.k;
      const widthOf = (k) => head.querySelector(`div[data-k="${k}"]`)?.offsetWidth || 0;
      const from = widthOf(key);
      // the name (and the folder, in a search) gives the room, down to its least
      const most = from + Math.max(0, this.search ? widthOf("name") - 120 + widthOf("dir") - 70 : widthOf("name") - 160);
      let moved = false;
      const move = (e) => {
        if (e.pointerId !== ev.pointerId) return;
        // a click, or the first half of a double one, is not a drag
        if (!moved && Math.abs(e.clientX - ev.clientX) < 3) return;
        if (!moved) {
          moved = true;
          head.setPointerCapture(ev.pointerId);
          head.classList.add("sizing");
          grip.classList.add("on");
        }
        this.colDrag = { key, px: Math.round(Math.max(COLS[key].min, Math.min(most, from + ev.clientX - e.clientX))) };
        this.template = this.columns().map((c) => c.width).join(" ");
        head.style.gridTemplateColumns = this.template;
        for (const r of this.rowsEl.children) r.style.gridTemplateColumns = this.template;
      };
      const end = (e) => {
        if (e.pointerId !== ev.pointerId) return;
        for (const [type, fn] of [["pointermove", move], ["pointerup", end], ["pointercancel", end]]) removeEventListener(type, fn);
        head.classList.remove("sizing");
        const drag = this.colDrag;
        this.colDrag = null;
        if (!drag) return;
        if (e.type === "pointerup" && drag.px !== prefs.colWidths[key]) save({ colWidths: { ...prefs.colWidths, [key]: drag.px } });
        else this.render();
      };
      for (const [type, fn] of [["pointermove", move], ["pointerup", end], ["pointercancel", end]]) addEventListener(type, fn);
    });
    head.addEventListener("dblclick", (ev) => {
      const key = ev.target.closest(".col-grip")?.dataset.k;
      if (!key || !(key in prefs.colWidths)) return;
      const { [key]: _, ...rest } = prefs.colWidths;
      save({ colWidths: rest });
    });
  }

  renderHead() {
    this.barWidth = null;
    const grid = this.view === "list";
    this.headEl.hidden = !grid;
    const cols = this.columns();
    this.template = cols.map((c) => c.width).join(" ");
    if (!grid) return;
    this.headEl.style.gridTemplateColumns = this.template;
    this.headEl.innerHTML = cols
      .map((c, i) => {
        const arrow = this.sort.key === c.key ? `<span class="arrow">${this.sort.dir > 0 ? "▲" : "▼"}</span>` : "";
        // the grip stands in the gap before its column
        const grip = c.min ? `<i class="col-grip${this.colDrag?.key === c.key ? " on" : ""}" data-k="${c.key}" style="grid-area:1/${i + 1}" title="${t("Trascina per cambiare la larghezza, doppio clic per quella predefinita")}"></i>` : "";
        return `<div data-k="${c.key}" class="${c.key === "size" ? "r" : ""}" style="grid-area:1/${i + 1}">${t(c.label)}${arrow}</div>${grip}`;
      })
      .join("");
    this.headEl.querySelectorAll("div").forEach((d) => (d.onclick = () => this.setSort(d.dataset.k)));
    this.headEl.oncontextmenu = (e) => {
      e.preventDefault();
      this.app.columnsMenu(e.clientX, e.clientY, this);
    };
  }

  /** Draws the rows (or tiles) in view, and only those. */
  paint(full = false) {
    const list = this.visible;
    const s = this.scroller;
    let empty = $(".empty-state", this.el);
    if (!list.length && !this.loading) {
      const msg = this.error
        ? `<div style="color:var(--crit)">${esc(this.error)}</div>`
        : this.search
          ? t("Nessun risultato")
          : this.filter
            ? t("Nessun elemento corrisponde al filtro")
            : t("Cartella vuota");
      const html = `<div><i class="gi">${glyph({ kind: "d", name: "" })}</i>${msg}</div>`;
      // in columns the message stays in the column of this folder
      if (!empty) (this.view === "columns" ? this.scroller : this.viewEl).append(h(`<div class="empty-state">${html}</div>`));
      else empty.innerHTML = html;
    } else if (empty) empty.remove();

    if (this.view === "grid") return this.paintGrid(full);
    // the header stops where the rows do: before the scrollbar
    const bar = s.offsetWidth - s.clientWidth;
    if (bar !== this.barWidth) {
      this.barWidth = bar;
      this.headEl.style.paddingRight = `calc(var(--strip) + ${13 + bar}px)`;
    }
    const rh = this.rowHeight();
    this.rowsEl.className = "rows";
    const heads = this.heads;
    this.rowsEl.style.height = (list.length + heads.length) * rh + "px";
    const first = Math.max(0, this.rowAt(s.scrollTop) - 8);
    const last = Math.min(list.length, this.rowAt(s.scrollTop + s.clientHeight) + 9);
    // the same rows as last time: only selection, cursor and cut change, so the
    // nodes stay (rebuilding them under the mouse breaks double clicks). Another width cuts
    // the names elsewhere
    const key = `l:${first}:${last}:${list.length}:${this.template}:${rh}:${s.clientWidth}:${heads.map((x) => x.at + (x.closed ? "c" : "")).join()}`;
    if (!full && key === this.paintKey && list === this.paintList) return this.refreshMarks();
    this.paintKey = key;
    this.paintList = list;
    const cols = this.columns();
    const cut = this.app.cutPaths();
    const lines = this.treeOn() && this.view === "list";
    if (lines) this.findBranches(list);
    let html = "";
    for (let i = first; i < last; i++) {
      const e = list[i];
      const cls = ["row", isHidden(e) ? "hidden-file" : "", this.sel.has(e.path) ? "sel" : "", i === this.cursor ? "cursor" : "", cut.has(e.path) ? "cut" : ""].join(" ");
      html += `<div class="${cls}" data-i="${i}" draggable="true" style="top:${this.rowTop(i)}px;grid-template-columns:${this.template}">`;
      if (lines) html += this.branchHTML(e, i, rh);
      for (const c of cols) html += this.cell(e, c);
      html += `</div>`;
    }
    heads.forEach((x, k) => {
      const top = (x.at + k) * rh;
      if (top < s.scrollTop - 8 * rh || top > s.scrollTop + s.clientHeight + 8 * rh) return;
      html += `<div class="group-head${x.closed ? " closed" : ""}" data-g="${esc(x.key)}" style="top:${top}px;height:${rh}px" role="button" aria-expanded="${!x.closed}">${svg("chev")}<b>${esc(x.label)}</b><span>${int(x.n)}</span></div>`;
    });
    this.askKids(list, first, last);
    if (cols.some((c) => FACT_COLS.includes(c.key))) this.askFacts(list, first, last);
    this.rowsEl.innerHTML = html;
    cutNames(this.rowsEl.querySelectorAll(".nm"), (el) => this.shown(list[+el.closest(".row")?.dataset.i]));
  }

  /** What `cutNames` needs of an item. */
  shown(e) {
    return e && { name: e.name, dir: isDirLike(e), positions: this.matches?.get(e.path)?.positions };
  }

  cell(e, c) {
    switch (c.key) {
      case "name": {
        const link = e.kind === "l" ? `<span class="link-target">→</span>` : "";
        const share = e.share?.volume ? `<span class="si-badge" style="margin-left:6px">${esc(e.share.volume)}</span>` : "";
        const m = this.matches?.get(e.path);
        return `<div class="cell name-cell">${this.twisty(e)}${iconHTML(e)}<span class="nm ${colorClass(e)}">${m ? highlight(e.name, m.positions, esc) : esc(e.name)}</span>${link}${share}</div>`;
      }
      case "dir":
        return `<div class="cell" style="color:var(--muted)" title="${esc(e.dir)}">${esc(e.dir)}</div>`;
      case "mode":
        return `<div class="cell ${c.cls}">${this.modeHTML(e)}</div>`;
      case "size": {
        if (isDirLike(e)) {
          const u = this.dirSizes.get(e.path);
          return `<div class="cell ${c.cls}">${u ? this.sizeHTML(u.bytes) + (u.partial ? "+" : "") : '<span class="dash">-</span>'}</div>`;
        }
        return `<div class="cell ${c.cls}">${this.sizeHTML(e.size)}</div>`;
      }
      case "mtime":
        return `<div class="cell ${c.cls}${prefs.todayHighlight && isToday(e.mtime) ? " today" : ""}" title="${esc(dateTime(e.mtime))}">${esc(prefs.relativeDates ? relative(e.mtime, prefs.fullDates) : ezaDate(e.mtime, prefs.fullDates))}</div>`;
      case "kind":
        return `<div class="cell" style="color:var(--muted)">${esc(kindLabel(e))}</div>`;
      case "btime":
      case "atime": {
        const sec = e[c.key];
        if (!sec) return `<div class="cell"><span class="dash">-</span></div>`;
        return `<div class="cell ${c.cls}" title="${esc(dateTime(sec))}">${esc(prefs.relativeDates ? relative(sec, prefs.fullDates) : ezaDate(sec, prefs.fullDates))}</div>`;
      }
      case "res": {
        const f = this.fact(e);
        return f?.width ? `<div class="cell ${c.cls}">${f.width}×${f.height}</div>` : `<div class="cell"></div>`;
      }
      case "dur": {
        const f = this.fact(e);
        return f?.duration ? `<div class="cell ${c.cls}">${shortDuration(f.duration * 1000)}</div>` : `<div class="cell"></div>`;
      }
      case "owner":
        // user:group; where the column is narrow the group goes first, then the user is cut
        if (!e.owner) return `<div class="cell"><span class="dash">-</span></div>`;
        return `<div class="cell own" title="${esc(e.owner)}:${esc(e.group || "")}"><span class="u">${esc(e.owner)}</span>${e.group ? `<span class="g">:${esc(e.group)}</span>` : ""}</div>`;
    }
    return "";
  }

  /** What the NAS said about a media file's pixels and length, while it is the same file. */
  fact(e) {
    const f = this.facts.get(e.path);
    return f && f.mtime === e.mtime && f.size === e.size ? f : null;
  }

  pixels(e) {
    const f = this.fact(e);
    return f?.width ? f.width * f.height : 0;
  }

  /**
   * The pixels and lengths of the pictures, films and songs of the folders that rows
   * first..last show (route facts, streamed: one line per file, drawn as they come).
   */
  askFacts(list, first, last) {
    if (this.archive || isRemote(this.path) || this.search) return;
    const dirs = new Set();
    for (let i = first; i < last; i++) {
      const e = list[i];
      if (e.kind === "d" || !isMedia(e) || this.fact(e)) continue;
      const dir = parentOf(e.path);
      if (!this.factsAsked.has(dir)) dirs.add(dir);
    }
    if (!dirs.size) return;
    this.factsAbort ||= new AbortController();
    const signal = this.factsAbort.signal;
    for (const dir of dirs) {
      this.factsAsked.add(dir);
      const byName = new Map();
      for (const e of [...this.entries, ...[...this.tree.values()].filter(Array.isArray).flat()]) if (parentOf(e.path) === dir) byName.set(e.name, e);
      let frame = 0;
      api.facts(dir, (line) => {
        const e = byName.get(line.name);
        if (!e) return;
        this.facts.set(e.path, { ...line, mtime: e.mtime, size: e.size });
        // drawn once a frame, and sorted again when the order hangs on it
        frame ||= requestAnimationFrame(() => {
          frame = 0;
          if (FACT_COLS.includes(this.sort.key)) this.refilter();
          this.paint(true);
        });
      }, signal).catch(() => {});
    }
  }

  /** Asks which folders among rows first..last show nothing, a moment after they appear. */
  askKids(list, first, last) {
    if (!this.treeOn() || this.archive || isRemote(this.path)) return;
    const gen = this.kidsGen;
    const hidden = !!prefs.showHidden;
    const want = new Map(); // parent → names
    for (let i = first; i < last; i++) {
      const e = list[i];
      if (e.kind !== "d" || e.share) continue;
      const k = this.kids.get(e.path);
      // asked per setting: hidden files shown or not are two questions
      if ((k && k.gen === gen && k.hidden === hidden) || this.kidsAsked.has(hidden + e.path)) continue;
      const dir = parentOf(e.path);
      if (!want.has(dir)) want.set(dir, []);
      want.get(dir).push(e.name);
    }
    if (!want.size) return;
    clearTimeout(this.kidsTimer);
    this.kidsTimer = setTimeout(async () => {
      if (gen !== this.kidsGen) return;
      let changed = false;
      await Promise.all(
        [...want].map(async ([dir, names]) => {
          const paths = names.map((n) => joinPath(dir, n));
          paths.forEach((p) => this.kidsAsked.add(hidden + p));
          try {
            const { empty } = await api.empties(dir, names, hidden);
            if (gen !== this.kidsGen) return;
            const none = new Set(empty);
            names.forEach((n, i) => {
              const has = !none.has(n);
              if (this.kids.get(paths[i])?.has !== has) changed = true;
              this.kids.set(paths[i], { has, gen, hidden });
            });
          } catch {
            // no answer: the arrows stay
          } finally {
            paths.forEach((p) => this.kidsAsked.delete(hidden + p));
          }
        }),
      );
      if (changed && gen === this.kidsGen) this.paint(true);
    }, 120);
  }

  /** The arrow that opens a folder in place, indented by its level (details view). */
  /** For each row, the levels that go on below it: bit n is set when the item it is in at level n (itself, at its own) has another after it. */
  findBranches(list) {
    if (this.branchList === list) return;
    this.branchList = list;
    this.branches = new Uint32Array(list.length);
    let below = 0;
    for (let i = list.length - 1; i >= 0; i--) {
      const own = 1 << Math.min(this.depthOf(list[i]), 30);
      // what is further in below this row belongs to it, or to a row after it
      this.branches[i] = below & (own | (own - 1));
      below = this.branches[i] | own;
    }
  }

  hasArrow(e) {
    return isDirLike(e) && (this.kids.get(e.path)?.has !== false || this.tree.has(e.path));
  }

  /** The lines that join the items of a folder: one down each level that goes on, a tick to the row's own icon, room for the arrow. */
  branchHTML(e, i, rh) {
    const own = Math.min(this.depthOf(e), 30);
    const below = this.branches[i];
    const x = (level) => level * 16 + 3.5; // the middle of the arrow: 16px a level, as in ryfile
    const mid = rh / 2;
    const gap = this.hasArrow(e) ? 6 : 0;
    let d = "";
    for (let l = 0; l < own; l++) if (below & (1 << l)) d += `M${x(l)} 0V${rh}`;
    if (i) d += `M${x(own)} 0V${mid - gap}`;
    if (below & (1 << own)) d += `M${x(own)} ${mid + gap}V${rh}`;
    d += `M${x(own) + Math.min(gap, 3)} ${mid - 0.5}H${x(own) + 8.5}`;
    return `<svg class="branch" aria-hidden="true"><path d="${d}"/></svg>`;
  }

  twisty(e) {
    if (!this.treeOn() || this.view !== "list") return "";
    // 4px into the row's padding, 16px a level: the arrow sits where ryfile's does
    const style = ` style="margin-left:${this.depthOf(e) * 16 - 4}px"`;
    if (!this.hasArrow(e)) return `<span class="twisty leaf"${style}></span>`;
    const state = this.tree.has(e.path) ? (this.tree.get(e.path) ? "open" : "open wait") : "";
    return `<span class="twisty ${state}" data-twisty${style}>${svg("chev")}</span>`;
  }

  modeHTML(e) {
    const s = modeString(e.kind, e.mode);
    const cls = (ch, i) => {
      if (i === 0) return ch === "d" ? "t-d" : ch === "l" ? "t-l" : "t-n";
      if (ch === "-") return "t-n";
      const user = i <= 3;
      if (ch === "r") return user ? "t-ur" : "t-r";
      if (ch === "w") return user ? "t-uw" : "t-w";
      if (ch === "x") return user ? (e.kind === "f" ? "t-ux" : "t-x") : "t-x";
      return "t-s";
    };
    return [...s].map((ch, i) => `<span class="${cls(ch, i)}">${ch}</span>`).join("");
  }

  sizeHTML(bytes) {
    const [n, u, mag] = sizeParts(bytes);
    const k = "bkmgtt"[mag] || "t";
    const unit = u === "B" ? "" : prefs.binarySizes ? u.replace("iB", "i").replace("B", "") : u;
    return `<span class="n-${k}">${n}</span><span class="u-${k}">${u === "B" ? "" : (prefs.llColumns ? "" : " ") + unit}</span>`;
  }

  /** Selection, cursor and cut marks on the nodes already drawn. */
  refreshMarks() {
    const cut = this.app.cutPaths();
    for (const el of this.rowsEl.children) {
      const i = +el.dataset.i;
      const e = this.visible[i];
      if (!e) continue;
      el.classList.toggle("sel", this.sel.has(e.path));
      el.classList.toggle("cursor", i === this.cursor);
      el.classList.toggle("cut", cut.has(e.path));
    }
  }

  paintGrid(full) {
    const list = this.visible;
    const s = this.scroller;
    const w = s.clientWidth - 16;
    const tw = prefs.size === "large" ? 150 : prefs.size === "small" ? 110 : 128;
    this.perRow = Math.max(1, Math.floor(w / tw));
    const cw = w / this.perRow;
    this.tileH = tw + 22;
    const rows = Math.ceil(list.length / this.perRow);
    this.rowsEl.className = "grid-rows";
    this.rowsEl.style.height = rows * this.tileH + 8 + "px";
    const firstRow = Math.max(0, Math.floor(s.scrollTop / this.tileH) - 2);
    const lastRow = Math.min(rows, Math.ceil((s.scrollTop + s.clientHeight) / this.tileH) + 2);
    const key = `g:${firstRow}:${lastRow}:${list.length}:${this.perRow}:${cw}`;
    if (!full && key === this.paintKey && list === this.paintList) return this.refreshMarks();
    this.paintKey = key;
    this.paintList = list;
    const cut = this.app.cutPaths();
    const slow = isRemote(this.path) || !!this.app.removableShare(this.path);
    const imageMax = slow ? GRID_IMAGE_MAX_SLOW : GRID_IMAGE_MAX;
    let html = "";
    for (let r = firstRow; r < lastRow; r++) {
      for (let c = 0; c < this.perRow; c++) {
        const i = r * this.perRow + c;
        if (i >= list.length) break;
        const e = list[i];
        const cls = ["tile", isHidden(e) ? "hidden-file" : "", this.sel.has(e.path) ? "sel" : "", i === this.cursor ? "cursor" : "", cut.has(e.path) ? "cut" : ""].join(" ");
        const kind = previewKind(e);
        let thumb = iconHTML(e, "keep");
        if (e.thumb) thumb = `<img loading="lazy" src="${api.thumb(e.path)}" alt="">`;
        else if (kind === "image" && e.size < imageMax && !/\.(heic|heif|tiff?)$/i.test(e.name)) thumb = `<img loading="lazy" src="${api.view(e.path)}" alt="">`;
        else if (isHeic(e.name) && e.size < Math.min(HEIC_LIMIT, imageMax)) thumb += `<img data-heic alt="">`;
        const sub = isDirLike(e) ? "" : size(e.size);
        html += `<div class="${cls}" data-i="${i}" draggable="true" style="left:${8 + c * cw}px;top:${4 + r * this.tileH}px;width:${cw - 6}px;height:${this.tileH - 6}px">
          <div class="thumb">${thumb}</div><div class="tname ${colorClass(e)}" title="${esc(e.name)}">${esc(e.name)}</div>${sub ? `<div class="tsub">${sub}</div>` : ""}</div>`;
      }
    }
    this.rowsEl.innerHTML = html;
    cutNames(this.rowsEl.querySelectorAll(".tname"), (el) => this.shown({ ...list[+el.closest(".tile").dataset.i], path: "" }));
    this.rowsEl.querySelectorAll("img").forEach((img) => (img.onerror = () => {
      const tile = img.closest(".tile");
      const e = list[+tile.dataset.i];
      img.replaceWith(h(iconHTML(e, "keep")));
    }));
    fillHeic(this.rowsEl, (img) => list[+img.closest(".tile").dataset.i], 384);
  }

  renderStatus() {
    const n = this.visible.length;
    const selList = this.visible.filter((e) => this.sel.has(e.path));
    let html = `<span>${count(n, "elemento", "elementi", int)}</span>`;
    if (this.archive) html += `<span class="ro">${svg("archive")} ${t("Archivio · sola lettura")}</span>`;
    const hidden = (this.search ? this.search.results : this.entries).filter(isHidden).length;
    if (!prefs.showHidden && hidden) html += `<span>${t("{n} nascosti", { n: int(hidden) })}</span>`;
    if (selList.length) {
      const bytes = this.outermost(selList).reduce((a, e) => a + (isDirLike(e) ? this.dirSizes.get(e.path)?.bytes || 0 : e.size), 0);
      html += `<span><b>${count(selList.length, "selezionato", "selezionati", int)}</b> · ${size(bytes)}</span>`;
    }
    if (this.search?.flat) {
      html += `<span>${this.search.running ? t("lettura delle sottocartelle…") : t("vista piatta")}${this.search.partial ? " · " + t("risultati parziali") : ""}</span>`;
    } else if (this.search) {
      html += `<span>${this.advanced ? t("Ricerca avanzata") + " · " : ""}${this.search.running ? t("ricerca in corso…") : t("{n} elementi esaminati", { n: int(this.search.scanned || 0) })}${this.search.partial ? " · " + t("risultati parziali") : ""}</span>`;
    }
    html += `<span class="grow"></span>`;
    const cb = this.app.clipboard;
    if (cb) html += `<span>${t(cb.op === "cut" ? "{n} da spostare" : "{n} da copiare", { n: int(cb.paths.length) })}</span>`;
    if (this.space && this.space.total) {
      const used = 1 - this.space.free / this.space.total;
      html += `<span class="space">${t("{f} liberi di {t}", { f: size(this.space.free), t: size(this.space.total) })}<span class="vol-bar ${used > 0.95 ? "full" : used > 0.85 ? "high" : ""}"><div style="width:${(used * 100).toFixed(1)}%"></div></span></span>`;
    }
    this.statusEl.innerHTML = html;
  }

  /**
   * The info panel follows the selection once it settles: arrows held
   * down do not read every item's preview and owner on the way.
   */
  renderInfo() {
    if (this.view === "columns") {
      clearTimeout(this.nextTimer);
      this.nextTimer = setTimeout(() => this.drawNext(), INFO_DELAY);
    }
    this.infoEl.hidden = !prefs.info;
    clearTimeout(this.infoTimer);
    this.infoAbort?.abort();
    this.infoAbort = null;
    if (!prefs.info) return;
    this.infoTimer = setTimeout(() => this.drawInfo(), INFO_DELAY);
  }

  async drawInfo() {
    if (!prefs.info) return;
    // a folder just opened shows itself, not its first item
    const list = this.selected();
    // a checksum being computed goes on only while its file is shown
    if (this.sumRun && !(list.length === 1 && list[0].path === this.sumRun.path)) this.sumRun.controller.abort();
    if (!list.length) {
      const name = (this.path.split("/").length === 2 && isRemote(this.path) ? this.app.connName(this.path) : baseName(this.path)) || t("Cartelle condivise");
      const dirEntry = { name, kind: "d", mode: 0o755, path: this.path };
      const pickable = this.path !== "/" && !this.archive && !(isRemote(this.path) && this.path.split("/").length === 2);
      this.infoEl.innerHTML = `<div class="preview-box ${pickable ? "pick" : ""}"${pickable ? ` title="${t("Cambia icona")}"` : ""}>${iconHTML(dirEntry, "keep")}</div><h3>${esc(name)}</h3><div class="kind">${t("Cartella")}</div>
        <dl class="facts"><dt>${t("Elementi")}</dt><dd>${int(this.visible.length)}</dd>${this.space ? `<dt>${t("Spazio libero")}</dt><dd>${size(this.space.free)}</dd>` : ""}</dl>`;
      if (pickable) $(".preview-box", this.infoEl).onclick = (ev) => pickIcon(ev.currentTarget, this.path);
      return;
    }
    if (list.length > 1) {
      const files = list.filter((e) => !isDirLike(e));
      const dirs = list.filter(isDirLike);
      // Folder sizes join the total once computed (Calcola, or earlier).
      const known = dirs.map((e) => this.dirSizes.get(e.path)).filter(Boolean);
      const done = known.length === dirs.length;
      const bytes = files.reduce((a, e) => a + e.size, 0) + known.reduce((a, u) => a + u.bytes, 0);
      const partial = known.some((u) => u.partial);
      const inside = known.reduce((a, u) => [a[0] + u.files, a[1] + Math.max(0, u.dirs - 1)], [0, 0]);
      this.infoEl.innerHTML = `<div class="preview-box">${svg("copy", "i")}</div><h3>${count(list.length, "elemento selezionato", "elementi selezionati", int)}</h3>
        <dl class="facts"><dt>${t("File")}</dt><dd>${int(files.length)}</dd><dt>${t("Cartelle")}</dt><dd>${int(dirs.length)}</dd>
        ${dirs.length && done
          ? `<dt>${t("Dimensione totale")}</dt><dd>${size(bytes)}${partial ? "+" : ""} <span style="color:var(--faint)">(${int(bytes)} B)</span></dd>
             <dt>${t("Contenuto")}</dt><dd>${count(files.length + inside[0], "file", "file", int)}, ${count(inside[1], "cartella", "cartelle", int)}</dd>`
          : `<dt>${t("Dimensione file")}</dt><dd>${size(bytes)}${known.length ? "+" : ""}</dd>`}</dl>
        ${dirs.length && !done ? `<div class="actions"><button class="btn small calc">${t("Calcola dimensione totale")}</button></div>` : ""}`;
      $(".calc", this.infoEl)?.addEventListener("click", () => this.app.computeSizes(this, list));
      return;
    }
    const e = list[0];
    const kind = previewKind(e);
    let preview = iconHTML(e, "keep");
    if (e.thumb) preview = `<img src="${api.thumb(e.path, true)}" alt="">`;
    else if (kind === "image" && e.size < 15 * 1024 * 1024 && !/\.(heic|heif|tiff?)$/i.test(e.name)) preview = `<img src="${api.view(e.path)}" alt="">`;
    else if (isHeic(e.name) && e.size < HEIC_LIMIT) preview += `<img data-heic alt="">`;
    const u = this.dirSizes.get(e.path);
    const sizeText = isDirLike(e) ? (u ? `${size(u.bytes)}${u.partial ? "+" : ""}` : `<button class="btn small calc">${t("Calcola")}</button>`) : `${size(e.size)} <span style="color:var(--faint)">(${int(e.size)} B)</span>`;
    const pickable = isDirLike(e) && !this.archive && !(isRemote(e.path) && e.path.split("/").length === 2);
    this.infoEl.innerHTML = `<div class="preview-box ${pickable ? "pick" : ""}"${pickable ? ` title="${t("Cambia icona")}"` : ""}>${preview}</div><h3>${esc(e.name)}</h3><div class="kind">${esc(kindLabel(e))}</div>
      <dl class="facts">
        <dt>${t("Dimensione")}</dt><dd>${sizeText}</dd>
        ${u ? `<dt>${t("Contenuto")}</dt><dd>${count(u.files, "file", "file", int)}, ${count(Math.max(0, u.dirs - 1), "cartella", "cartelle", int)}</dd>` : ""}
        <dt>${t("Modificato")}</dt><dd>${esc(dateTime(e.mtime))}</dd>
        <dt>${t("Permessi")}</dt><dd class="pm" style="font-family:var(--mono)">${this.modeHTML(e)}</dd>
        <dt>${t("Proprietario")}</dt><dd class="owner">…</dd>
        <dt>${t("Percorso")}</dt><dd style="font-family:var(--mono);font-size:11.5px">${esc(this.app.displayPath(e.path))}</dd>
      </dl>
      <div class="actions">
        ${isDirLike(e) ? "" : `<button class="btn small dl">${svg("download")} ${t("Scarica")}</button><button class="btn small info-preview">${svg("eye")} ${t("Anteprima")}</button>`}
        ${this.app.editable(this, e) ? `<button class="btn small info-edit">${svg("rename")} ${t("Modifica")}</button>` : ""}
        <button class="btn small cp">${svg("link")} ${t("Copia percorso")}</button>
      </div>
      ${this.checksumable(e) ? checksumHTML() : ""}`;
    $(".calc", this.infoEl)?.addEventListener("click", () => this.app.computeSizes(this, [e]));
    if (pickable) $(".preview-box", this.infoEl).onclick = (ev) => pickIcon(ev.currentTarget, e.path);
    $(".dl", this.infoEl)?.addEventListener("click", () => this.app.download([e]));
    $(".info-preview", this.infoEl)?.addEventListener("click", () => this.app.quickLook(this));
    $(".info-edit", this.infoEl)?.addEventListener("click", () => this.app.edit(this, e));
    $(".cp", this.infoEl).onclick = () => this.app.copyPaths([e], "nas");
    if ($(".checksum", this.infoEl)) this.bindChecksum(e, $(".checksum", this.infoEl));
    fillHeic(this.infoEl, () => e, 1024);
    if (e.share) {
      $(".owner", this.infoEl).textContent = e.share.comment || "—";
      return;
    }
    const controller = (this.infoAbort = new AbortController());
    try {
      const st = await api.stat(e.path, controller.signal);
      if (controller.signal.aborted) return;
      if (st.archive) {
        $(".owner", this.infoEl).textContent = "—";
        $(".facts", this.infoEl).insertAdjacentHTML("beforeend", `<dt>${t("Archivio")}</dt><dd>${esc(st.owner)}</dd>`);
      } else if (st.remote) $(".owner", this.infoEl).textContent = st.server;
      else $(".owner", this.infoEl).textContent = `${st.owner} : ${st.group}`;
      if (st.target) $(".facts", this.infoEl).insertAdjacentHTML("beforeend", `<dt>${t("Destinazione")}</dt><dd style="font-family:var(--mono)">${esc(st.target)}</dd>`);
      if (!st.archive && !st.remote && isMedia(e)) {
        const m = await api.media(e.path, controller.signal);
        if (controller.signal.aborted) return;
        const html = mediaFacts(m);
        if (html) $(".facts", this.infoEl).insertAdjacentHTML("afterend", `<dl class="facts media">${html}</dl>`);
      }
    } catch {
      if (!controller.signal.aborted) $(".owner", this.infoEl).textContent = "—";
    } finally {
      if (this.infoAbort === controller) this.infoAbort = null;
    }
  }

  /**
   * The info panel's checksum: computed on the NAS when asked (a big file
   * takes a while, with a bar), kept for the file as long as it does not
   * change, copied with a click, compared with a pasted one.
   */
  /** A file of the NAS, not inside an archive: its checksum can be computed. */
  checksumable(e) {
    return e.kind === "f" && !isRemote(e.path) && !this.archive;
  }

  /** The checksum of `e` in a dialog of its own (the info panel is hidden on a phone). */
  checksumDialog(e) {
    const dlg = dialog(`<div class="dlg-head"><div class="dlg-icon">${svg("shield")}</div><h2>${esc(e.name)}</h2></div>
      <div class="dlg-body">${checksumHTML()}</div>
      <div class="dlg-foot"><button class="btn primary">${t("Chiudi")}</button></div>`, { cls: "sum-dlg" });
    $(".dlg-foot .btn", dlg).onclick = () => dlg.close();
    dlg.addEventListener("close", () => this.sumRun?.path === e.path && this.sumRun.controller.abort());
    this.bindChecksum(e, $(".checksum", dlg));
  }

  bindChecksum(e, box) {
    const algoSel = $(".sum-algo", box);
    const go = $(".sum-go", box);
    const out = $(".sum-out", box);
    const key = () => `${e.path}\n${e.size}\n${e.mtime}\n${algoSel.value}`;
    const show = (hash) => {
      out.innerHTML = `<button class="sum-hash" title="${t("Copia")}">${esc(hash)}</button>
        <input class="input sum-cmp" placeholder="${t("Incolla un checksum da confrontare")}" spellcheck="false" autocomplete="off"><div class="sum-verdict" role="status"></div>`;
      $(".sum-hash", out).onclick = () => copyText(hash);
      const cmp = $(".sum-cmp", out);
      cmp.oninput = () => {
        const v = cmp.value.trim().toLowerCase().split(/\s/)[0];
        const verdict = $(".sum-verdict", out);
        verdict.className = "sum-verdict" + (v ? (v === hash ? " ok" : " bad") : "");
        verdict.textContent = v ? (v === hash ? t("Uguale") : t("Diverso")) : "";
      };
    };
    // the panel is drawn again often: what it shows comes from the pane's state
    const refresh = () => {
      if (!box.isConnected) return;
      const known = this.sums.get(key());
      const run = this.sumRun?.key === key() ? this.sumRun : null;
      go.hidden = !!(known || run);
      if (known) show(known);
      else if (run) {
        if (!$(".sum-prog", out)) {
          out.innerHTML = `<div class="sum-prog"><div class="pbar thin"><div class="fill"></div></div><button class="icon-btn sum-stop" title="${t("Annulla")}" aria-label="${t("Annulla")}">${svg("stop")}</button></div>`;
          $(".sum-stop", out).onclick = () => run.controller.abort();
        }
        $(".pbar", out).style.setProperty("--p", `${run.pct}%`);
      } else out.innerHTML = "";
    };
    algoSel.onchange = () => {
      sumAlgo = algoSel.value;
      this.sumRun?.controller.abort();
      refresh();
    };
    go.onclick = async () => {
      const run = (this.sumRun = { key: key(), path: e.path, pct: 0, controller: new AbortController() });
      run.refresh = refresh;
      refresh();
      try {
        let hash = null;
        let failed = null;
        await api.checksum(e.path, algoSel.value, (line) => {
          if (line.size) {
            run.pct = (line.done / line.size) * 100;
            run.refresh();
          }
          if (line.hash) hash = line.hash;
          if (line.error) failed = line.error;
        }, run.controller.signal);
        if (failed) throw new Error(failed);
        if (!hash) throw new Error(t("risposta incompleta"));
        this.sums.set(run.key, hash);
        if (this.sums.size > 200) this.sums.delete(this.sums.keys().next().value);
      } catch (err) {
        if (!run.controller.signal.aborted) errorToast(err);
      } finally {
        if (this.sumRun === run) this.sumRun = null;
      }
      run.refresh();
    };
    // a run started before this drawing reports to it from now on
    if (this.sumRun?.key === key()) this.sumRun.refresh = refresh;
    refresh();
  }

  // ---------- pointer ----------
  // ---------- columns view ----------
  // The folders above this one stand in columns on the left, each with the
  // way down marked; this folder is the list in the middle, with all the
  // usual keys and actions; the folder under the cursor peeks on the right.

  cacheColumn(path, entries) {
    this.colCache.delete(path);
    this.colCache.set(path, entries);
    // the 40 latest are plenty: a long path, and a few folders peeked at
    while (this.colCache.size > 40) this.colCache.delete(this.colCache.keys().next().value);
  }

  async columnList(path) {
    if (this.colCache.has(path)) return this.colCache.get(path);
    let entries;
    if (path === "/") {
      const shares = await this.app.freshShares();
      entries = shares.map((s) => ({ name: s.name, kind: "d", size: 0, mtime: 0, mode: 0o755, path: "/" + s.name, share: s }));
    } else {
      const data = await api.list(path);
      entries = data.entries.map((e) => ({ ...e, path: joinPath(path, e.name) }));
    }
    this.cacheColumn(path, entries);
    return entries;
  }

  /** The other columns: by name, folders first, hidden files as the pane shows them. */
  sortColumn(entries) {
    const list = prefs.showHidden ? [...entries] : entries.filter((e) => !isHidden(e));
    return list.sort((a, b) => (prefs.foldersFirst ? (isDirLike(b) ? 1 : 0) - (isDirLike(a) ? 1 : 0) : 0) || collator.compare(a.name, b.name));
  }

  columnHTML(path, entries, on) {
    let html = `<div class="mcol" data-path="${esc(path)}">`;
    for (const e of this.sortColumn(entries)) {
      const dir = isDirLike(e);
      html += `<div class="mrow${e.path === on ? " on" : ""}${isHidden(e) ? " hidden-file" : ""}${dir ? " dir" : ""}" data-p="${esc(e.path)}" title="${esc(e.name)}">${iconHTML(e)}<span class="nm ${colorClass(e)}">${esc(e.name)}</span>${dir ? `<span class="mchev">${svg("chev")}</span>` : ""}</div>`;
    }
    return html + `</div>`;
  }

  /** The names that do not fit in the columns beside, whole again first when the room changed. */
  cutColumns(box, again = false) {
    const names = box.querySelectorAll(".mrow .nm");
    if (again) names.forEach((el) => (el.textContent = el.parentElement.title));
    cutNames(names, (el) => ({ name: el.parentElement.title, dir: el.parentElement.classList.contains("dir") }));
  }

  /** A column's rows: a click opens that folder with the row picked, as Finder does. */
  bindColumn(col) {
    const path = col.dataset.path;
    col.addEventListener("click", (ev) => {
      const row = ev.target.closest(".mrow");
      if (row) this.go(path, { select: row.dataset.p });
    });
    col.addEventListener("dblclick", (ev) => {
      const row = ev.target.closest(".mrow");
      const e = row && !row.classList.contains("dir") && this.colCache.get(path)?.find((x) => x.path === row.dataset.p);
      if (e) this.app.open(this, e);
    });
    col.addEventListener("contextmenu", (ev) => ev.preventDefault());
    this.app.makeDropTarget(col, (ev) => {
      const row = ev?.target.closest(".mrow.dir");
      return row ? row.dataset.p : path === "/" ? null : path;
    }, (ev) => ev.target.closest(".mrow.dir") || col, (d, dry) => d !== path && d !== this.path && (dry || this.go(d), true));
    const on = $(".mrow.on", col);
    if (on) col.scrollTop = on.offsetTop - col.clientHeight / 2 + on.offsetHeight / 2;
  }

  /** The columns of the folders above this one, from the shared folders (or the connection) down. */
  async renderColumns() {
    if (this.view !== "columns") {
      this.mcolsEl.replaceChildren();
      this.mnextEl.replaceChildren();
      this.viewEl.classList.remove("columns");
      return;
    }
    this.viewEl.classList.add("columns");
    const parts = this.path.split("/").filter(Boolean);
    let base = "/";
    if (isRemote(this.path)) base = "/" + parts.shift();
    const chain = [];
    let acc = base === "/" ? "" : base;
    let at = base;
    for (const p of parts) {
      acc += "/" + p;
      chain.push([at, acc]);
      at = acc;
    }
    const key = `${prefs.showHidden}:${prefs.foldersFirst}:` + chain.map((c) => c.join(">")).join("|");
    const seq = ++this.colSeq;
    // the same columns as now (a selection change, a repaint): leave them be
    if (key === this.colKey && this.mcolsEl.childElementCount === chain.length) return this.scrollColumns();
    this.colKey = key;
    const lists = await Promise.all(chain.map(([dir]) => this.columnList(dir).catch(() => [])));
    if (seq !== this.colSeq || this.view !== "columns") return;
    this.mcolsEl.innerHTML = chain.map(([dir, on], i) => this.columnHTML(dir, lists[i], on)).join("");
    this.cutColumns(this.mcolsEl);
    this.mcolsEl.querySelectorAll(".mcol").forEach((c) => this.bindColumn(c));
    this.scrollColumns();
  }

  /** Keep the folder in view and the one peeked at beside it. */
  scrollColumns() {
    // this folder's column always whole; the one peeked at beside it as far as it fits
    const v = this.viewEl;
    v.scrollLeft = Math.max(0, Math.min(this.scroller.offsetLeft, v.scrollWidth - v.clientWidth));
  }

  /** The right-hand column: what the folder under the cursor holds, or the file itself. */
  async drawNext() {
    if (this.view !== "columns") return;
    const list = this.selected();
    const e = list.length === 1 ? list[0] : null;
    const seq = ++this.nextSeq;
    if (!e) return this.mnextEl.replaceChildren();
    if (isDirLike(e) && !this.search) {
      let entries;
      try {
        entries = await this.columnList(e.path);
      } catch (err) {
        if (seq === this.nextSeq) this.mnextEl.innerHTML = `<div class="mnote" style="color:var(--crit)">${esc(err.message)}</div>`;
        return;
      }
      if (seq !== this.nextSeq) return;
      this.mnextEl.innerHTML = entries.length ? this.columnHTML(e.path, entries, null) : `<div class="mnote">${t("Cartella vuota")}</div>`;
      this.cutColumns(this.mnextEl);
      const col = $(".mcol", this.mnextEl);
      if (col) this.bindColumn(col);
    } else if (!isDirLike(e) && !prefs.info) {
      // with the info panel open the file is shown there already
      const kind = previewKind(e);
      let preview = iconHTML(e, "keep");
      if (e.thumb) preview = `<img src="${api.thumb(e.path, true)}" alt="">`;
      else if (kind === "image" && e.size < 15 * 1024 * 1024 && !/\.(heic|heif|tiff?)$/i.test(e.name)) preview = `<img src="${api.view(e.path)}" alt="">`;
      else if (isHeic(e.name) && e.size < HEIC_LIMIT) preview += `<img data-heic alt="">`;
      this.mnextEl.innerHTML = `<div class="mfile"><div class="preview-box">${preview}</div><div class="mfname">${esc(e.name)}</div><div class="mfsub">${esc(kindLabel(e))} · ${size(e.size)}</div><div class="mfsub">${esc(dateTime(e.mtime))}</div></div>`;
      fillHeic(this.mnextEl, () => e, 1024);
    } else this.mnextEl.replaceChildren();
    this.scrollColumns();
  }

  indexAt(target) {
    const el = target.closest(".row, .tile");
    return el ? +el.dataset.i : -1;
  }

  bindPointer() {
    const s = this.scroller;
    s.addEventListener("click", (ev) => {
      const head = ev.target.closest(".group-head");
      if (head) return this.toggleGroup(head.dataset.g);
      const i = this.indexAt(ev.target);
      if (i < 0) return;
      // the arrow opens or closes the folder, the selection stays as it is
      if (ev.target.closest("[data-twisty]")) return this.toggleOpen(this.visible[i]);
      if (ev.shiftKey) this.moveCursor(i, { extend: true });
      else if (ev.ctrlKey || ev.metaKey) {
        this.cursor = i;
        this.anchor = i;
        this.toggleAtCursor();
      } else {
        this.moveCursor(i);
        if (prefs.singleClick) this.app.open(this, this.visible[i]);
      }
    });
    s.addEventListener("dblclick", (ev) => {
      if (ev.target.closest("[data-twisty]")) return;
      const i = this.indexAt(ev.target);
      if (i >= 0 && !prefs.singleClick) this.app.open(this, this.visible[i]);
    });
    s.addEventListener("auxclick", (ev) => {
      const i = this.indexAt(ev.target);
      if (ev.button === 1 && i >= 0 && isDirLike(this.visible[i])) {
        ev.preventDefault();
        this.app.newTab(this.visible[i].path, false);
      }
    });
    s.addEventListener("contextmenu", (ev) => {
      ev.preventDefault();
      // the Menu key or Shift+F10: the item under the cursor, not the empty space
      if (ev.button !== 2 && !["mouse", "pen", "touch"].includes(ev.pointerType) && this.indexAt(ev.target) < 0) return this.keyboardMenu();
      const i = this.indexAt(ev.target);
      if (i >= 0 && !this.sel.has(this.visible[i].path)) this.moveCursor(i);
      if (i < 0) {
        this.sel.clear();
        this.paint();
        this.renderStatus();
      }
      this.app.contextMenu(this, i >= 0 ? this.visible[i] : null, ev.clientX, ev.clientY);
    });
    // back to the files: text selected elsewhere no longer takes Ctrl+C
    s.addEventListener("mousedown", (ev) => ev.target.closest("input") || getSelection().removeAllRanges());
    // rubber band selection from the empty space
    s.addEventListener("mousedown", (ev) => {
      if (ev.button !== 0 || this.indexAt(ev.target) >= 0 || ev.target.closest(".rename-input, .group-head")) return;
      if (ev.offsetX > s.clientWidth) return; // the scrollbar
      const box = s.getBoundingClientRect();
      const x0 = ev.clientX - box.left + s.scrollLeft;
      const y0 = ev.clientY - box.top + s.scrollTop;
      const base = ev.ctrlKey || ev.shiftKey ? new Set(this.sel) : new Set();
      if (!ev.ctrlKey && !ev.shiftKey) {
        this.sel.clear();
        this.paint();
      }
      let band = null;
      const move = (m) => {
        // kept inside the list: past its edges it would make it scroll further
        const x1 = Math.max(0, Math.min(s.clientWidth, m.clientX - box.left + s.scrollLeft));
        const y1 = Math.max(0, Math.min(Math.max(s.clientHeight, this.rowsEl.offsetHeight), m.clientY - box.top + s.scrollTop));
        if (!band && Math.abs(x1 - x0) + Math.abs(y1 - y0) < 5) return;
        if (!band) band = this.rowsEl.parentElement.appendChild(h(`<div class="marquee"></div>`));
        const [l, r, tp, b] = [Math.min(x0, x1), Math.max(x0, x1), Math.min(y0, y1), Math.max(y0, y1)];
        Object.assign(band.style, { left: l + "px", top: tp + "px", width: r - l + "px", height: b - tp + "px" });
        const hit = new Set(base);
        if (this.view === "grid") {
          const cw = (s.clientWidth - 16) / this.perRow;
          // only the rows of tiles the band crosses, not every item of the folder
          const a = Math.max(0, Math.floor((tp - 4) / this.tileH));
          const z = Math.min(Math.ceil(this.visible.length / this.perRow) - 1, Math.floor((b - 4) / this.tileH));
          for (let row = a; row <= z; row++) {
            for (let c = 0; c < this.perRow; c++) {
              const e = this.visible[row * this.perRow + c];
              if (!e) break;
              const cx = 8 + c * cw;
              const cy = 4 + row * this.tileH;
              if (cx < r && cx + cw > l && cy < b && cy + this.tileH > tp) hit.add(e.path);
            }
          }
        } else {
          const a = this.rowAt(tp);
          const z = Math.min(this.visible.length - 1, this.rowAt(b));
          // within the strip beside the rows it touches none
          const strip = parseFloat(getComputedStyle(this.viewEl).getPropertyValue("--strip"));
          if (r > strip && l < s.clientWidth - strip) for (let i = a; i <= z; i++) hit.add(this.visible[i].path);
        }
        this.sel = hit;
        this.paint();
        // scroll while dragging at the edges
        if (m.clientY > box.bottom - 20) s.scrollTop += 20;
        if (m.clientY < box.top + 20) s.scrollTop -= 20;
      };
      const up = () => {
        removeEventListener("mousemove", move);
        removeEventListener("mouseup", up);
        band?.remove();
        this.renderStatus();
        this.renderInfo();
        this.app.selectionChanged(this);
      };
      addEventListener("mousemove", move);
      addEventListener("mouseup", up);
    });
    s.addEventListener("dragstart", (ev) => {
      const i = this.indexAt(ev.target);
      if (i < 0) return ev.preventDefault();
      if (!this.sel.has(this.visible[i].path)) this.moveCursor(i);
      const list = this.targets();
      const paths = list.map((e) => e.path);
      // out of a snapshot nothing moves: a drop copies
      const fixed = this.writable === false || list.some((e) => e.readonly || isDsmFolder(e));
      ev.dataTransfer.setData("application/x-synofile", JSON.stringify({ paths, from: this.path }));
      this.app.dragPaths = paths;
      if (fixed) ev.dataTransfer.setData("application/x-synofile-fixed", "1");
      ev.dataTransfer.setData("text/plain", paths.join("\n"));
      ev.dataTransfer.effectAllowed = fixed ? "copy" : "copyMove";
      const ghost = h(`<div style="position:fixed;top:-100px;padding:6px 12px;border-radius:8px;background:var(--accent);color:#fff;font-weight:600">${esc(paths.length === 1 ? baseName(paths[0]) : t("{n} elementi", { n: paths.length }))}</div>`);
      document.body.append(ghost);
      ev.dataTransfer.setDragImage(ghost, 10, 10);
      setTimeout(() => ghost.remove());
    });
  }

  /** The context menu opened from the keyboard, under the cursor's row. */
  keyboardMenu() {
    if (!this.visible.length) {
      const r = this.scroller.getBoundingClientRect();
      return this.app.contextMenu(this, null, r.left + 40, r.top + 20);
    }
    const cur = this.visible[this.cursor];
    if (!this.sel.has(cur.path)) this.moveCursor(this.cursor);
    else this.ensureVisible();
    // scrolled into view just now: draw the rows there before measuring
    this.paint();
    const row = this.rowsEl.querySelector(`[data-i="${this.cursor}"]`);
    const r = (row || this.scroller).getBoundingClientRect();
    this.app.contextMenu(this, cur, r.left + Math.min(60, r.width / 2), row ? r.bottom : r.top + 20);
  }

  bindDrop() {
    // folder rows take drops; the empty space means this folder
    this.app.makeDropTarget(this.scroller, (ev) => {
      const i = ev ? this.indexAt(ev.target) : -1;
      const e = i >= 0 ? this.visible[i] : null;
      if (e && isDirLike(e)) return e.path;
      return this.path === "/" ? null : this.path;
    }, (ev) => {
      const i = this.indexAt(ev.target);
      const e = i >= 0 ? this.visible[i] : null;
      return e && isDirLike(e) ? ev.target.closest(".row, .tile") : null;
    }, (d, dry) => d !== this.path && (dry || this.go(d), true));
  }

  // ---------- inline rename ----------
  rename() {
    // a folder and things inside it are all renamed (the deepest first), not only the folder
    const chosen = this.visible.filter((e) => this.sel.has(e.path));
    const many = (chosen.length ? chosen : this.targets()).filter((x) => !x.share);
    if (many.length > 1) return this.app.renameMany(this, many);
    const e = this.visible[this.cursor];
    if (!e || e.share) return;
    this.app.renamePrompt(this, e);
  }
}
