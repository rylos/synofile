// The advanced search (Ctrl+Alt+F): below the pane's folder, by name (words,
// wildcards or a regular expression), text inside the files, size, date,
// type, with folders left out; the searches can be saved under a name.
// The results are the pane's usual search results.

import { t } from "./i18n.js";
import { esc } from "./format.js";
import { svg } from "./icons.js";
import { dialog, promptBox, confirmBox, toast } from "./ui.js";
import { prefs, save } from "./prefs.js";
import { isRemote } from "./conns.js";

const UNITS = { KB: 1024, MB: 1024 ** 2, GB: 1024 ** 3 };
const BLANK = { name: "", mode: "words", text: "", tmax: 16, min: "", max: "", unit: "MB", after: "", before: "", kind: "", ext: "", skip: "" };
let last = { ...BLANK };

/** The search's parameters for the route search, from the dialog's values. */
export function params(o) {
  const p = { adv: 1, mode: o.mode, budget: 60, limit: 5000 };
  if (o.text.trim()) Object.assign(p, { text: o.text.trim(), tmax: o.tmax || 16 });
  if (o.min !== "") p.min = Math.round(+o.min * UNITS[o.unit]);
  if (o.max !== "") p.max = Math.round(+o.max * UNITS[o.unit]);
  // the days from local midnight: "to" takes the whole of its day
  if (o.after) p.after = new Date(o.after + "T00:00").getTime() / 1000;
  if (o.before) p.before = new Date(o.before + "T00:00").getTime() / 1000 + 86400;
  if (o.kind) p.kind = o.kind;
  if (o.ext.trim()) p.ext = o.ext.trim();
  if (o.skip.trim()) p.skip = o.skip.trim();
  return p;
}

/** Whether the search asks anything: a name, or one of the other conditions. */
export function asksAnything(o) {
  return Object.keys(params(o)).some((k) => !["adv", "mode", "budget", "limit"].includes(k)) || !!o.name.trim();
}

export function advancedSearch(app, pane) {
  if (pane.path === "/" || pane.archive || isRemote(pane.path)) return toast(t("La ricerca avanzata è nelle cartelle del NAS: aprine una"));
  const dlg = dialog(`
    <form method="dialog">
      <div class="dlg-head"><div class="dlg-icon">${svg("search")}</div><h2>${t("Ricerca avanzata")}</h2></div>
      <div class="dlg-body adv">
        <div class="hint adv-where">${esc(t("In {s} e nelle sue sottocartelle", { s: app.displayPath(pane.path) }))}</div>
        <div class="ren-row adv-saved">
          <label class="field inline"><span>${t("Ricerche salvate")}</span><select class="input a-saved"></select></label>
          <button type="button" class="btn small a-save">${t("Salva…")}</button>
          <button type="button" class="btn small a-del" hidden>${t("Elimina")}</button>
        </div>
        <div class="adv-grid">
          <label class="field"><span>${t("Nome")}</span><input type="text" class="a-name" spellcheck="false" autocomplete="off"></label>
          <label class="field"><span>${t("Come")}</span><select class="input a-mode">
            <option value="words">${t("parole (tutte nel nome)")}</option><option value="glob">${t("jolly * e ?")}</option><option value="regex">${t("espressione regolare")}</option></select></label>
          <label class="field"><span>${t("Testo dentro i file")}</span><input type="text" class="a-text" spellcheck="false" autocomplete="off"></label>
          <label class="field"><span>${t("Solo file fino a (MB)")}</span><input type="number" class="input a-tmax" min="1" max="1024"></label>
          <label class="field"><span>${t("Dimensione da")}</span><input type="number" class="input a-min" min="0" step="any"></label>
          <div class="adv-pair">
            <label class="field"><span>${t("a")}</span><input type="number" class="input a-max" min="0" step="any"></label>
            <label class="field"><span>&nbsp;</span><select class="input a-unit">${Object.keys(UNITS).map((u) => `<option>${u}</option>`).join("")}</select></label>
          </div>
          <label class="field"><span>${t("Modificato dal")}</span><input type="date" class="input a-after"></label>
          <label class="field"><span>${t("al")}</span><input type="date" class="input a-before"></label>
          <label class="field"><span>${t("Tipo")}</span><select class="input a-kind">
            <option value="">${t("file e cartelle")}</option><option value="f">${t("solo file")}</option><option value="d">${t("solo cartelle")}</option></select></label>
          <label class="field"><span>${t("Estensioni")}</span><input type="text" class="a-ext" placeholder="jpg png pdf" spellcheck="false" autocomplete="off"></label>
          <label class="field adv-wide"><span>${t("Cartelle da saltare")}</span><input type="text" class="a-skip" placeholder="node_modules, .git" spellcheck="false" autocomplete="off"></label>
        </div>
        <div class="hint">${t("Il testo si cerca solo nei file di testo: quelli binari sono saltati. Una ricerca nel contenuto può richiedere fino a un minuto.")}</div>
        <div class="hint err" role="status"></div>
      </div>
      <div class="dlg-foot"><button type="button" class="btn a-reset">${t("Ripristina")}</button><span style="flex:1"></span><button type="button" class="btn cancel">${t("Annulla")}</button><button class="btn primary">${t("Cerca")}</button></div>
    </form>`, { wide: true, cls: "adv-dlg" });
  const q = (s) => dlg.querySelector(s);
  const fields = Object.fromEntries(Object.keys(BLANK).map((k) => [k, q(`.a-${k}`)]));
  const put = (o) => {
    for (const [k, el] of Object.entries(fields)) el.value = o[k] ?? BLANK[k];
  };
  const read = () => Object.fromEntries(Object.entries(fields).map(([k, el]) => [k, k === "tmax" ? Math.max(1, Math.min(1024, +el.value || 16)) : el.value]));
  const err = q(".err");
  const check = () => {
    err.textContent = "";
    const o = read();
    if (o.mode === "regex" && o.name) {
      try {
        new RegExp(o.name);
      } catch {
        err.textContent = t("Espressione regolare non valida");
        return false;
      }
    }
    return true;
  };
  fields.name.addEventListener("input", check);
  fields.mode.addEventListener("change", check);
  const savedSel = q(".a-saved");
  const fillSaved = (pick = "") => {
    const own = prefs.savedSearches || [];
    savedSel.innerHTML = `<option value="">—</option>` + own.map((s, i) => `<option value="${i}">${esc(s.name)}</option>`).join("");
    savedSel.value = pick;
    q(".a-del").hidden = pick === "";
  };
  fillSaved();
  savedSel.onchange = () => {
    q(".a-del").hidden = savedSel.value === "";
    const s = (prefs.savedSearches || [])[+savedSel.value];
    if (savedSel.value !== "" && s) put({ ...BLANK, ...s.o });
    check();
  };
  q(".a-save").onclick = async () => {
    const name = await promptBox({ title: t("Salva la ricerca"), label: t("Nome"), icon: "search", note: t("Una con lo stesso nome viene sostituita.") });
    if (!name?.trim()) return;
    const own = (prefs.savedSearches || []).filter((s) => s.name !== name.trim());
    own.push({ name: name.trim(), o: read() });
    own.sort((a, b) => a.name.localeCompare(b.name));
    save({ savedSearches: own });
    fillSaved(String(own.findIndex((s) => s.name === name.trim())));
  };
  q(".a-del").onclick = async () => {
    const own = prefs.savedSearches || [];
    const s = own[+savedSel.value];
    if (!s || !(await confirmBox({ title: t("Eliminare la ricerca salvata?"), message: esc(s.name), ok: t("Elimina"), danger: true, icon: "trash" }))) return;
    save({ savedSearches: own.filter((x) => x !== s) });
    fillSaved();
  };
  q(".a-reset").onclick = () => {
    put(BLANK);
    fillSaved();
    check();
  };
  q(".cancel").onclick = () => dlg.close();
  put(pane.advanced?.o || last);
  fields.name.focus();
  fields.name.select();
  q("form").onsubmit = (ev) => {
    ev.preventDefault();
    if (!check()) return;
    const o = read();
    if (!asksAnything(o)) {
      err.textContent = t("Scrivi almeno una condizione");
      return;
    }
    last = o;
    dlg.close();
    pane.advancedSearch(o, params(o));
  };
}
