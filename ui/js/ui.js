// Small pieces of interface shared by everything: toasts, the context
// menu, modal dialogs and the folder picker.

import { esc, isDirLike } from "./format.js";
import { svg, FOLDER_GLYPH, shareGlyph } from "./icons.js";
import { t } from "./i18n.js";
import { api } from "./api.js";
import { prefs, save } from "./prefs.js";

export const $ = (sel, root = document) => root.querySelector(sel);
export const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];

export function h(html) {
  const tpl = document.createElement("template");
  tpl.innerHTML = html.trim();
  return tpl.content.firstElementChild;
}

// ---- toasts ----
/** `more`: a second button, [label, what it does]. */
export function toast(message, { kind = "info", action, onAction, more, timeout = 4200 } = {}) {
  const icon = kind === "error" ? "alert" : kind === "ok" ? "check" : "info";
  const buttons = [action && [action, onAction], more].filter(Boolean);
  const el = h(`<div class="toast ${kind}">${svg(icon)}<span class="msg">${esc(message)}</span>${buttons.map(([label]) => `<button>${esc(label)}</button>`).join("")}</div>`);
  $("#toasts").append(el);
  const close = () => el.remove();
  el.querySelectorAll("button").forEach((b, i) => (b.onclick = () => {
    close();
    buttons[i][1]?.();
  }));
  setTimeout(close, timeout);
  return close;
}

export function errorToast(e) {
  toast(e?.message || String(e), { kind: "error", timeout: 6500 });
}

// ---- context menu ----
let menuClose = null;

/** items: {label, icon, key, action, danger, disabled} | "-" | {title} */
export function openMenu(x, y, items) {
  closeMenu();
  const menu = $("#menu");
  menu.innerHTML = "";
  const buttons = [];
  for (const item of items) {
    if (!item) continue;
    if (item === "-") {
      // no separator first, after a title or after another one
      const last = menu.lastElementChild;
      if (last && last.tagName !== "HR" && !last.classList.contains("mlabel")) menu.append(document.createElement("hr"));
      continue;
    }
    if (item.title) {
      menu.append(h(`<div class="mlabel">${esc(item.title)}</div>`));
      continue;
    }
    const b = h(
      `<button class="${item.danger ? "danger" : ""}" ${item.disabled ? "disabled" : ""}>${item.icon ? svg(item.icon) : '<span style="width:16px"></span>'}<span>${esc(item.label)}</span>${item.key ? `<span class="k">${esc(item.key.split("+").map((k) => k && t(k)).join("+"))}</span>` : ""}</button>`,
    );
    b.onclick = () => {
      closeMenu();
      item.action?.();
    };
    menu.append(b);
    buttons.push(b);
  }
  if (menu.lastElementChild?.tagName === "HR") menu.lastElementChild.remove();
  menu.hidden = false;
  const r = menu.getBoundingClientRect();
  menu.style.left = Math.max(4, Math.min(x, innerWidth - r.width - 6)) + "px";
  menu.style.top = Math.max(4, Math.min(y, innerHeight - r.height - 6)) + "px";
  let hot = -1;
  const onKey = (e) => {
    if (e.key === "Escape") return closeMenu(), e.preventDefault();
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      hot = (hot + (e.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
      buttons.forEach((b, i) => b.classList.toggle("hot", i === hot));
    }
    if (e.key === "Enter" && hot >= 0) {
      e.preventDefault();
      buttons[hot].click();
    }
    e.stopPropagation();
  };
  const onDown = (e) => {
    if (!menu.contains(e.target)) closeMenu();
  };
  // closed before the listeners went on (two menus asked for in a row): they never go on,
  // or they would stay for good and take every key of the page
  let closed = false;
  setTimeout(() => {
    if (closed) return;
    document.addEventListener("mousedown", onDown, true);
    document.addEventListener("keydown", onKey, true);
  });
  menuClose = () => {
    closed = true;
    document.removeEventListener("mousedown", onDown, true);
    document.removeEventListener("keydown", onKey, true);
    menu.hidden = true;
  };
}

export function closeMenu() {
  menuClose?.();
  menuClose = null;
}

// ---- dialogs ----
export function dialog(html, { wide = false, cls = "" } = {}) {
  const dlg = h(`<dialog class="dlg ${wide ? "wide" : ""} ${cls}" tabindex="-1">${html}</dialog>`);
  document.body.append(dlg);
  dlg.addEventListener("close", () => setTimeout(() => dlg.remove(), 50));
  dlg.addEventListener("keydown", (e) => e.stopPropagation());
  dlg.showModal();
  // no button should look pressed on opening; callers focus their fields
  dlg.focus();
  return dlg;
}

export function confirmBox({ title, message, items = [], ok = t("OK"), danger = false, icon = "alert", extra = "" }) {
  return new Promise((resolve) => {
    const list = items.length
      ? `<div class="item-list">${items.slice(0, 50).map((i) => `<div>${i}</div>`).join("")}${items.length > 50 ? `<div>… ${t("e altri {n}", { n: items.length - 50 })}</div>` : ""}</div>`
      : "";
    const dlg = dialog(`
      <div class="dlg-head"><div class="dlg-icon ${danger ? "danger" : ""}">${svg(icon)}</div><h2>${esc(title)}</h2></div>
      <div class="dlg-body"><p>${message}</p>${list}${extra}</div>
      <div class="dlg-foot"><button class="btn" value="no">${t("Annulla")}</button><button class="btn ${danger ? "danger" : "primary"}" value="ok">${esc(ok)}</button></div>`);
    let result = false;
    dlg.querySelectorAll(".dlg-foot button").forEach((b) => (b.onclick = () => {
      result = b.value === "ok";
      dlg.close();
    }));
    dlg.addEventListener("close", () => resolve(result ? dlg : null));
    dlg.querySelector(".dlg-foot .btn:last-child").focus();
  });
}

export function promptBox({ title, label, value = "", ok = t("OK"), select, icon = "rename", validate, note }) {
  return new Promise((resolve) => {
    const dlg = dialog(`
      <form method="dialog">
        <div class="dlg-head"><div class="dlg-icon">${svg(icon)}</div><h2>${esc(title)}</h2></div>
        <div class="dlg-body"><label class="field"><span>${esc(label)}</span><input type="text" value="${esc(value)}" spellcheck="false" autocomplete="off"></label>${note ? `<div class="hint">${esc(note)}</div>` : ""}<div class="hint err"></div></div>
        <div class="dlg-foot"><button type="button" class="btn cancel">${t("Annulla")}</button><button class="btn primary">${esc(ok)}</button></div>
      </form>`);
    const input = dlg.querySelector("input");
    const err = dlg.querySelector(".err");
    let result = null;
    input.focus();
    if (select) input.setSelectionRange(...select(value));
    else input.select();
    dlg.querySelector(".cancel").onclick = () => dlg.close();
    dlg.querySelector("form").onsubmit = (e) => {
      const v = input.value;
      const problem = validate?.(v);
      if (problem) {
        e.preventDefault();
        err.textContent = problem;
        err.style.color = "var(--crit)";
        return;
      }
      result = v;
    };
    dlg.addEventListener("close", () => resolve(result));
  });
}

const RECENT_MAX = 8;
const normPath = (p) => "/" + p.split("/").filter(Boolean).join("/");

/**
 * Lets the user choose a folder on the NAS: resolves its path or null. A
 * click picks a folder of the list, a double click opens it; OK takes the
 * one picked, else the folder shown. The path can be typed (Tab completes
 * the name of a folder). With `purpose` (copy, move, extract) the picker
 * starts where that purpose last ended when `start` is not given, and the
 * choice goes among the recent folders.
 */
export function pickFolder({ title, start, ok, purpose }) {
  return new Promise((resolve) => {
    const recent = (prefs.pickerRecent || []).slice(0, RECENT_MAX);
    const dlg = dialog(`
      <div class="dlg-head"><div class="dlg-icon">${svg("move")}</div><h2>${esc(title)}</h2></div>
      <div class="dlg-body">
        <div class="picker"><label class="picker-path">${svg("drive")}<input type="text" spellcheck="false" autocomplete="off" title="${esc(t("Scrivi un percorso: Tab completa il nome, Invio ci va"))}"></label><div class="picker-list"></div></div>
        <div class="hint err picker-err"></div>
      </div>
      <div class="dlg-foot"><div class="left"><button class="btn small mk">${svg("folderPlus")} ${t("Nuova cartella")}</button>${recent.length ? `<select class="recent" title="${esc(t("Cartelle recenti"))}"><option value="">${t("Recenti")}</option>${recent.map((p) => `<option value="${esc(p)}">${esc(p)}</option>`).join("")}</select>` : ""}</div><button class="btn cancel">${t("Annulla")}</button><button class="btn primary ok">${esc(ok)}</button></div>`, { cls: "picker-dlg" });
    const last = purpose && prefs.pickerLast?.[purpose];
    let current = normPath(start || last || "/");
    let picked = null;
    let result = null;
    let seq = 0;
    let rows = [];
    const input = dlg.querySelector(".picker-path input");
    const list = dlg.querySelector(".picker-list");
    const okBtn = dlg.querySelector(".ok");
    const err = dlg.querySelector(".picker-err");
    const showPath = () => {
      const p = picked || current;
      okBtn.disabled = p === "/";
      input.value = p;
      input.placeholder = t("Cartelle condivise");
    };
    // the folders in `dir`: the shared folders and the connections at the top
    async function folders(dir) {
      if (dir === "/") {
        const { shares } = await api.shares();
        const out = shares.filter((s) => s.writable).map((s) => ({ name: s.name, path: "/" + s.name, glyph: shareGlyph(s.name) }));
        // the remote connections after the shared folders
        const { conns } = await api.conns().catch(() => ({ conns: [] }));
        out.push(...conns.map((c) => ({ name: c.name, path: "/:" + c.id, glyph: svg("server") })));
        return out;
      }
      const { entries } = await api.list(dir);
      return entries
        .filter(isDirLike)
        .sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true }))
        .map((e) => ({ name: e.name, path: dir + "/" + e.name, glyph: FOLDER_GLYPH }));
    }
    /** Shows `path`; false when it cannot be listed (the folder shown stays). */
    async function go(path) {
      const mine = ++seq;
      const before = current;
      err.textContent = "";
      list.innerHTML = `<div class="hint" style="padding:8px">${t("Caricamento…")}</div>`;
      try {
        const found = await folders(path);
        if (mine !== seq) return false;
        current = path;
        picked = null;
        rows = found;
        dlg.querySelector(".mk").disabled = path === "/";
        showPath();
        const shown = path === "/" ? found : [{ name: "..", path: path.split("/").slice(0, -1).join("/") || "/", glyph: "", up: true }, ...found];
        list.innerHTML = "";
        for (const r of shown) {
          const b = h(`<button><i class="gi ez-dir">${r.glyph}</i><span>${esc(r.name)}</span></button>`);
          b.ondblclick = () => go(r.path);
          b.onclick = () => {
            // ".." is a way up, not a folder to pick
            if (r.up) return go(r.path);
            const again = picked === r.path;
            list.querySelectorAll("button.sel").forEach((x) => x.classList.remove("sel"));
            picked = again ? null : r.path;
            b.classList.toggle("sel", !again);
            showPath();
          };
          list.append(b);
        }
        if (!found.length) list.insertAdjacentHTML("beforeend", `<div class="hint" style="padding:8px">${t("Nessuna sottocartella")}</div>`);
        return true;
      } catch (e) {
        if (mine !== seq) return false;
        err.textContent = e.message;
        err.style.color = "var(--crit)";
        // a typed path that is not there: the list of the folder shown comes back
        if (before !== path) go(before).then(() => (err.textContent = e.message));
        else list.innerHTML = "";
        return false;
      }
    }
    // Tab completes the last name of the path typed, like a shell
    async function complete() {
      const v = input.value;
      const cut = v.lastIndexOf("/");
      const dir = normPath(v.slice(0, cut + 1));
      const part = v.slice(cut + 1).toLowerCase();
      let names;
      try {
        names = dir === current ? rows : await folders(dir);
      } catch {
        return;
      }
      if (input.value !== v) return;
      const hits = names.filter((r) => r.name.toLowerCase().startsWith(part));
      if (!hits.length) return;
      if (hits.length === 1) return go(hits[0].path);
      // more than one: as far as they agree
      let common = hits[0].name;
      for (const r of hits) while (!r.name.toLowerCase().startsWith(common.toLowerCase())) common = common.slice(0, -1);
      if (common.length > part.length) input.value = (dir === "/" ? "/" : dir + "/") + common;
      const shown = dir === current;
      list.querySelectorAll("button").forEach((b) => b.classList.toggle("sel", shown && hits.some((r) => r.name === b.textContent)));
    }
    input.addEventListener("keydown", (e) => {
      if (e.key === "Tab" && !e.shiftKey && input.value && input.value !== (picked || current)) {
        e.preventDefault();
        complete();
      } else if (e.key === "Enter") {
        e.preventDefault();
        go(normPath(input.value));
      } else if (e.key === "Escape" && input.value !== (picked || current)) {
        // first Esc puts the path back, the second closes
        e.preventDefault();
        showPath();
      }
    });
    dlg.querySelector(".recent")?.addEventListener("change", (e) => {
      if (e.target.value) go(e.target.value);
      e.target.value = "";
    });
    dlg.querySelector(".mk").onclick = async () => {
      const name = await promptBox({ title: t("Nuova cartella"), label: t("Nome"), value: t("Nuova cartella"), icon: "folderPlus" });
      if (!name) return;
      try {
        await api.mkdir(current, name);
        go(current + "/" + name);
      } catch (e) {
        errorToast(e);
      }
    };
    dlg.querySelector(".cancel").onclick = () => dlg.close();
    okBtn.onclick = async () => {
      // a path typed and not yet opened: open it first, it is the choice if it is there
      const typed = normPath(input.value);
      if (typed !== (picked || current) && !(await go(typed))) return;
      result = picked || current;
      if (result === "/") return;
      if (purpose) save({ pickerLast: { ...prefs.pickerLast, [purpose]: result }, pickerRecent: [result, ...(prefs.pickerRecent || []).filter((p) => p !== result)].slice(0, RECENT_MAX) });
      dlg.close();
    };
    dlg.addEventListener("close", () => resolve(result));
    // a start folder gone since: the shared folders
    go(current).then((shown) => !shown && current !== "/" && go("/"));
  });
}

/** Text to the clipboard, also where the page is not https (DSM on the LAN). */
export async function writeClipboard(text) {
  try {
    return await navigator.clipboard.writeText(text);
  } catch {}
  const back = document.activeElement;
  const ta = h(`<textarea style="position:fixed;opacity:0"></textarea>`);
  ta.value = text;
  // with a dialog open nothing outside it takes the focus, and the copy would take something else
  ([...document.querySelectorAll("dialog[open]")].at(-1) || document.body).append(ta);
  ta.select();
  document.execCommand("copy");
  ta.remove();
  back?.focus({ preventScroll: true });
}

export async function copyText(text) {
  await writeClipboard(text);
  toast(t("Copiato negli appunti"), { kind: "ok", timeout: 1800 });
}
