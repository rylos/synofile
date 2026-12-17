// The tabs of the window, and the one or two panes each holds: restoring,
// opening, closing, reordering and switching them. Methods of App (main.js).

import { prefs, save } from "./prefs.js";
import { t, tn } from "./i18n.js";
import { esc, int, joinPath, parentOf, baseName } from "./format.js";
import { api } from "./api.js";
import { svg, glyph, shareGlyph, folderGlyphHTML } from "./icons.js";
import { $, h, openMenu, promptBox, confirmBox, toast } from "./ui.js";
import { Pane } from "./pane.js";
import { isRemote } from "./conns.js";

export class Tab {
  constructor(app, state) {
    this.id = Math.random().toString(36).slice(2);
    this.panes = (state.panes || [{ path: state.path || "/" }]).map((p) => new Pane(app, p));
    this.split = this.panes.length > 1;
    this.active = Math.min(state.active || 0, this.panes.length - 1);
    this.loaded = false; // the panes of a tab restored in the background load when first shown
    // a pinned tab stays first in the bar, small, and is not closed by Ctrl+W
    this.pinned = !!state.pinned;
  }

  /** Loads the panes' folders, the first time only. */
  ensureLoaded() {
    if (this.loaded) return;
    this.loaded = true;
    this.ready = Promise.all(this.panes.map((p) => p.load()));
  }
  get pane() {
    return this.panes[this.active];
  }
  get state() {
    return { panes: this.panes.map((p) => p.state), active: this.active, ...(this.pinned && { pinned: true }) };
  }
}

export const tabMethods = {
  restoreTabs() {
    const saved = prefs.tabs;
    let list = saved?.list?.length ? saved.list : [{ panes: [{ path: "/" }] }];
    if (prefs.startIn === "shares") list = [{ panes: [{ path: "/" }] }];
    else if (prefs.startIn === "folder") list = [{ panes: [{ path: prefs.startFolder || "/" }] }];
    const q = new URLSearchParams(location.search);
    if (q.get("path")) list = [{ panes: [{ path: q.get("path"), view: q.get("view") || undefined }] }];
    for (const s of list) this.tabs.push(new Tab(this, s));
    const cur = this.tabs[prefs.startIn === "last" ? Math.min(saved?.current || 0, this.tabs.length - 1) : 0];
    // the other tabs load their folders when first shown
    this.switchTab(cur);
    if (q.get("path") && q.get("select")) this.selectWhenReady(cur, q.get("select"));
    // ?space=/path opens its analysis (the README screenshot)
    if (q.get("space")) this.analyseSpace(q.get("space"));
    // another DSM app opening a folder while the window is already up
    // (SYNO.SDS.AppLaunch, relayed by synofile.js); one that came before
    // the tabs existed waits for them
    for (const m of this.pendingOpen || []) this.openAt(m.path, m.select);
    this.pendingOpen = null;
  },

  /** Listens for the window's loader asking to open a folder. */
  bindOpenMessages() {
    addEventListener("message", (ev) => {
      if (ev.source !== window.parent || ev.origin !== location.origin) return;
      const m = ev.data;
      if (m?.type !== "synofile:open" || typeof m.path !== "string") return;
      if (!this.tabs.length) (this.pendingOpen ||= []).push(m);
      else this.openAt(m.path, m.select);
    });
  },

  /** A new tab at path, with select (a name in it, or a full path) picked. */
  openAt(path, select) {
    const tab = this.newTab(path);
    if (select) this.selectWhenReady(tab, select);
  },

  selectWhenReady(tab, select) {
    tab.ensureLoaded();
    const pane = tab.pane;
    const full = select.startsWith("/") ? select : pane.path.replace(/\/$/, "") + "/" + select;
    tab.ready?.then(() => pane.selectPath(full));
  },

  saveTabs() {
    clearTimeout(this.tabTimer);
    this.tabTimer = setTimeout(() => {
      save({ tabs: { list: this.tabs.map((t) => t.state), current: this.tabs.indexOf(this.current) } });
    }, 400);
  },

  /** Where Ctrl+T and the + of the tab bar open (Settings → Behaviour). */
  newTabPath() {
    if (prefs.newTabIn === "shares") return "/";
    if (prefs.newTabIn === "folder") return prefs.startFolder || "/";
    return this.pane?.path || "/";
  },

  newTab(path = "/", activate = true) {
    const tab = new Tab(this, { panes: [{ path, view: this.pane?.view }] });
    const at = this.current ? this.tabs.indexOf(this.current) + 1 : this.tabs.length;
    this.tabs.splice(at, 0, tab);
    tab.ensureLoaded();
    if (activate) this.switchTab(tab);
    else this.renderTabs();
    this.saveTabs();
    return tab;
  },

  closeTab(tab = this.current, force = false) {
    if (tab.pinned && !force) return toast(t("La scheda è fissata: sbloccala per chiuderla"));
    if (this.tabs.length === 1) {
      // the last tab goes back to the start instead of closing
      tab.panes.forEach((p) => p.go("/"));
      return;
    }
    const i = this.tabs.indexOf(tab);
    this.closed.push(tab.state);
    this.tabs.splice(i, 1);
    if (tab === this.current) this.switchTab(this.tabs[Math.min(i, this.tabs.length - 1)]);
    else this.renderTabs();
    this.saveTabs();
  },

  reopenTab() {
    const s = this.closed.pop();
    if (!s) return;
    const tab = new Tab(this, s);
    this.tabs.push(tab);
    this.switchTab(tab);
  },

  switchTab(tab) {
    if (!tab) return;
    this.current = tab;
    // the order of use, for Ctrl+Tab: the newest first
    this.used = [tab, ...(this.used || []).filter((x) => x !== tab && this.tabs.includes(x))];
    tab.ensureLoaded();
    const ws = $("#workspace");
    ws.innerHTML = "";
    ws.classList.toggle("split", tab.split);
    tab.panes.forEach((p, i) => {
      p.el.classList.toggle("active", i === tab.active);
      ws.append(p.el);
      p.render();
    });
    this.renderTabs();
    this.renderSidebar();
    this.pane.focus();
    this.saveTabs();
  },

  cycleTab(d) {
    const i = this.tabs.indexOf(this.current);
    this.switchTab(this.tabs[(i + d + this.tabs.length) % this.tabs.length]);
  },

  /**
   * Alt+\\ (Ctrl+Tab where the browser lets it through): the tabs in the order they were last
   * used, listed while the key is held; letting it go opens the one picked (Alt+PageDown/PageUp
   * follow the bar instead).
   */
  usedTab(d, hold = "Control") {
    const list = [...(this.used || []).filter((x) => this.tabs.includes(x)), ...this.tabs.filter((x) => !this.used?.includes(x))];
    if (list.length < 2) return;
    if (!this.picking) {
      const el = h(`<div class="tab-switch" role="listbox" aria-label="${t("Schede usate di recente")}"></div>`);
      document.body.append(el);
      const done = (ok) => {
        removeEventListener("keyup", up, true);
        removeEventListener("blur", cancel);
        const pick = this.picking;
        this.picking = null;
        el.remove();
        if (ok) this.switchTab(pick.list[pick.i]);
      };
      // letting the key held go opens the tab picked
      const up = (e) => e.key === hold && done(true);
      const cancel = () => done(false);
      addEventListener("keyup", up, true);
      addEventListener("blur", cancel);
      this.picking = { list, i: 0, el, done };
    }
    const pick = this.picking;
    pick.i = (pick.i + d + pick.list.length) % pick.list.length;
    pick.el.innerHTML = pick.list
      .map((tab, i) => `<div class="ts-item${i === pick.i ? " on" : ""}" role="option" aria-selected="${i === pick.i}" data-i="${i}">${this.tabIcon(tab.pane.path)}<span>${esc(this.tabName(tab))}</span><small>${esc(this.displayPath(tab.pane.path))}</small></div>`)
      .join("");
    pick.el.querySelectorAll(".ts-item").forEach((x) => (x.onmousedown = (e) => {
      e.preventDefault();
      pick.i = +x.dataset.i;
      pick.done(true);
    }));
  },

  tabIcon(path) {
    const name = this.pathName(path) || t("Cartelle condivise");
    return `<span class="tab-icon">${isRemote(path) ? svg("server") : path === "/" ? shareGlyph("homes") : folderGlyphHTML(path, name, glyph({ kind: "d", name }))}</span>`;
  },

  tabName(tab) {
    const name = this.pathName(tab.pane.path) || t("Cartelle condivise");
    return tab.split ? `${name} | ${this.pathName(tab.panes[1 - tab.active].path) || "NAS"}` : name;
  },

  pinTab(tab) {
    tab.pinned = !tab.pinned;
    // the pinned ones first, in the order they were pinned
    const pinned = this.tabs.filter((x) => x.pinned && x !== tab);
    const rest = this.tabs.filter((x) => !x.pinned && x !== tab);
    this.tabs = [...pinned, tab, ...rest];
    this.renderTabs();
    this.saveTabs();
  },

  /** The menu of a tab (right click): pin, close, the saved layouts. */
  tabMenu(tab, x, y) {
    const others = this.tabs.filter((o) => o !== tab && !o.pinned);
    openMenu(x, y, [
      tab && { label: tab.pinned ? t("Sblocca la scheda") : t("Fissa la scheda"), icon: "pin", action: () => this.pinTab(tab) },
      tab && { label: t("Chiudi scheda"), icon: "close", key: tab.pinned ? "" : "Ctrl+W", action: () => this.closeTab(tab, true) },
      tab && others.length && { label: t("Chiudi le altre schede"), action: () => others.forEach((o) => this.closeTab(o)) },
      "-",
      ...this.layoutItems(),
    ]);
  },

  /** Layouts: the open tabs saved under a name, to open them again all together. */
  layoutItems() {
    const layouts = prefs.layouts || [];
    return [
      { title: t("Layout") },
      { label: t("Salva le schede come layout…"), icon: "plus", action: () => this.saveLayout() },
      ...layouts.map((l) => ({ label: l.name, icon: "layers", key: int(l.tabs.length), action: () => this.openLayout(l) })),
      layouts.length && { label: t("Elimina un layout…"), icon: "trash", action: () => this.deleteLayoutMenu() },
    ];
  },

  async saveLayout() {
    const layouts = prefs.layouts || [];
    // the pinned tabs stay open anyway: not part of a layout
    const tabs = this.tabs.filter((x) => !x.pinned);
    if (!tabs.length) return toast(t("Solo schede fissate: non c'è niente da salvare"));
    const name = await promptBox({
      title: t("Salva le schede come layout"),
      label: t("Nome"),
      value: "",
      icon: "layers",
      note: tn(tabs.length, "La scheda aperta (non fissata), con la sua cartella; un layout con lo stesso nome viene sostituito.", "Le {n} schede aperte (non fissate), con le loro cartelle; un layout con lo stesso nome viene sostituito.", { n: tabs.length }),
      validate: (v) => (v.trim() ? "" : t("Scrivi un nome")),
    });
    if (!name?.trim()) return;
    const entry = { name: name.trim(), tabs: tabs.map((x) => x.state), current: Math.max(0, tabs.indexOf(this.current)) };
    save({ layouts: [...layouts.filter((l) => l.name !== entry.name), entry].sort((a, b) => a.name.localeCompare(b.name)) });
    toast(t("Layout «{s}» salvato", { s: entry.name }));
  },

  /** Opens a layout in place of the tabs not pinned. */
  openLayout(l) {
    const keep = this.tabs.filter((x) => x.pinned);
    const tabs = l.tabs.map((s) => new Tab(this, { ...s, pinned: false }));
    this.tabs = [...keep, ...tabs];
    this.used = [];
    this.switchTab(tabs[Math.min(l.current || 0, tabs.length - 1)] || this.tabs[0]);
  },

  deleteLayoutMenu() {
    const r = $("#tabs").getBoundingClientRect();
    openMenu(r.left + 20, r.bottom, [
      { title: t("Elimina un layout") },
      ...(prefs.layouts || []).map((l) => ({
        label: l.name,
        icon: "trash",
        action: async () => {
          if (await confirmBox({ title: t("Eliminare il layout?"), message: esc(l.name), ok: t("Elimina"), danger: true, icon: "trash" }))
            save({ layouts: (prefs.layouts || []).filter((x) => x !== l) });
        },
      })),
    ]);
  },

  renderTabs() {
    const el = $("#tabs");
    el.innerHTML = "";
    for (const tab of this.tabs) {
      const p = tab.pane;
      const name = this.pathName(p.path) || t("Cartelle condivise");
      // on a server: the connection's icon, and its name after the folder's (at its top it is the name already)
      const remote = isRemote(p.path);
      const conn = remote && p.path.split("/").filter(Boolean).length > 1 ? this.connName(p.path) : "";
      const icon = remote ? svg("server") : p.path === "/" ? shareGlyph("homes") : folderGlyphHTML(p.path, name, glyph({ kind: "d", name }));
      const other = tab.split ? `${tab.lock ? "🔒" : "|"} ${this.pathName(tab.panes[1 - tab.active].path) || "NAS"}` : "";
      const b = h(`<div class="tab ${tab === this.current ? "active" : ""}${tab.pinned ? " pinned" : ""}" role="tab" title="${esc(this.displayPath(p.path))}${tab.pinned ? " · " + esc(t("fissata")) : ""}" draggable="true">
        <span class="tab-icon">${icon}</span>
        ${conn ? `<span class="tab-text"><span class="tab-label">${esc(name)}</span><span class="tab-conn">· ${esc(conn)}</span>${other && `<span class="tab-label">${esc(other)}</span>`}</span>` : `<span class="tab-label">${esc(other ? `${name} ${other}` : name)}</span>`}
        <button class="tab-close" title="${t("Chiudi scheda")} (Ctrl+W)">${svg("close")}</button></div>`);
      b.onclick = (e) => {
        if (!e.target.closest(".tab-close")) this.switchTab(tab);
      };
      b.onauxclick = (e) => e.button === 1 && this.closeTab(tab);
      b.oncontextmenu = (e) => {
        e.preventDefault();
        e.stopPropagation();
        this.tabMenu(tab, e.clientX, e.clientY);
      };
      b.querySelector(".tab-close").onclick = () => this.closeTab(tab);
      // reorder by dragging the tab itself
      b.addEventListener("dragstart", (e) => {
        if (e.target !== b) return;
        e.dataTransfer.setData("application/x-synofile-tab", tab.id);
        e.dataTransfer.effectAllowed = "move";
      });
      b.addEventListener("dragover", (e) => {
        if (e.dataTransfer.types.includes("application/x-synofile-tab")) {
          e.preventDefault();
          b.classList.add("drop");
        }
      });
      b.addEventListener("dragleave", () => b.classList.remove("drop"));
      b.addEventListener("drop", (e) => {
        const id = e.dataTransfer.getData("application/x-synofile-tab");
        if (!id) return;
        e.preventDefault();
        e.stopPropagation();
        b.classList.remove("drop");
        const from = this.tabs.findIndex((x) => x.id === id);
        const to = this.tabs.indexOf(tab);
        if (from < 0 || from === to) return;
        const [moved] = this.tabs.splice(from, 1);
        this.tabs.splice(to, 0, moved);
        // a pinned tab stays among the pinned ones, the others after them
        if (moved.pinned !== tab.pinned) this.tabs.sort((a, b) => b.pinned - a.pinned);
        this.renderTabs();
        this.saveTabs();
      });
      // files dragged over a tab: wait a moment, then switch to it
      this.makeDropTarget(b, () => (tab.pane.path === "/" ? null : tab.pane.path));
      b.addEventListener("dragenter", (e) => {
        if (e.dataTransfer.types.includes("application/x-synofile-tab")) return;
        clearTimeout(this.tabHover);
        this.tabHover = setTimeout(() => tab !== this.current && this.switchTab(tab), 650);
      });
      b.addEventListener("dragleave", () => clearTimeout(this.tabHover));
      el.append(b);
    }
  },

  isSplit() {
    return !!this.current?.split;
  },

  activate(pane) {
    const tab = this.current;
    const i = tab.panes.indexOf(pane);
    if (i < 0 || i === tab.active) return;
    tab.active = i;
    tab.panes.forEach((p, k) => p.el.classList.toggle("active", k === i));
    this.renderTabs();
    this.renderSidebar();
  },

  other() {
    const tab = this.current;
    return tab.split ? tab.panes[1 - tab.active] : null;
  },

  /**
   * Navigation lock (Ctrl+Shift+L, with two panes): the other pane follows, one level
   * down into the folder of the same name or up as many levels; a jump elsewhere takes
   * it to the folder paired with that one, if a lock was ever started there.
   */
  toggleLock() {
    const tab = this.current;
    if (!tab.split) return toast(t("Il blocco della navigazione è per il doppio pannello (F3)"));
    tab.lock = !tab.lock;
    if (tab.lock) {
      // the two folders as a pair, both ways
      const [a, b] = tab.panes.map((p) => p.path);
      save({ folderPairs: { ...prefs.folderPairs, [a]: b, [b]: a } });
    }
    toast(tab.lock ? t("Navigazione bloccata: l'altro pannello segue (Ctrl+Shift+L per sbloccare)") : t("Navigazione sbloccata"));
    this.renderTabs();
  },

  followLock(pane, from, to) {
    const tab = this.current;
    if (!tab?.lock || !tab.split || this.following || from === to || !tab.panes.includes(pane)) return;
    const other = tab.panes.find((p) => p !== pane);
    let dest = null;
    if (to.startsWith(from === "/" ? "/" : from + "/")) dest = joinPath(other.path, to.slice(from === "/" ? 1 : from.length + 1));
    else if (from.startsWith(to === "/" ? "/" : to + "/")) {
      const up = from.slice(to.length).split("/").filter(Boolean).length;
      dest = "/" + other.path.split("/").filter(Boolean).slice(0, -up).join("/");
    } else dest = prefs.folderPairs?.[to] || null;
    if (!dest || dest === other.path) return;
    this.following = true;
    // a folder the other side does not have: it stays where it is
    const there = parentOf(dest) === "/" ? Promise.resolve(true) : api.exists(parentOf(dest), [baseName(dest)]).then((r) => r.taken.length > 0, () => false);
    there
      .then((ok) => ok && tab.lock && other.go(dest))
      .finally(() => (this.following = false));
  },

  toggleSplit() {
    const tab = this.current;
    if (tab.split) {
      tab.lock = false;
      tab.panes.splice(1 - tab.active, 1);
      tab.active = 0;
      tab.split = false;
    } else {
      const p = new Pane(this, { path: this.pane.path, view: this.pane.view, sort: { ...this.pane.sort } });
      tab.panes.push(p);
      tab.split = true;
      p.load();
    }
    this.switchTab(tab);
  },
};
