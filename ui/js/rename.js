// Renaming many items at once: a name made of pieces ([N] the old name,
// [C] a counter, [D] the date…), a search and replace, a case, with every
// new name shown before anything changes.

import { api } from "./api.js";
import { t, tn, count } from "./i18n.js";
import { esc, int, baseName, parentOf, joinPath, isDirLike, noDate } from "./format.js";
import { svg } from "./icons.js";
import { dialog, toast, errorToast, promptBox, confirmBox } from "./ui.js";
import { prefs, save } from "./prefs.js";
import { isRemote } from "./conns.js";
import { renameFolderIcons } from "./iconpick.js";
import { recordRename } from "./undo.js";

const BLANK = { name: "[N]", ext: "[E]", find: "", repl: "", regex: false, matchCase: false, kase: "keep", start: 1, step: 1, digits: 2 };
let last = { ...BLANK };

// ready-made ways of renaming, offered before the ones the user saved
const PRESETS = [
  { label: "Foto: data e ora dello scatto", o: { name: "[exif_date] [exif_time]" } },
  { label: "Foto: cartella e numero", o: { name: "[P] [C]", digits: 3 } },
  { label: "Musica: traccia - artista - titolo", o: { name: "[track] - [artist] - [title]" } },
  { label: "Data davanti al nome", o: { name: "[D] [N]" } },
  { label: "Numero davanti al nome", o: { name: "[C] [N]" } },
  { label: "Spazi in trattini bassi", o: { find: " ", repl: "_" } },
  { label: "Trattini bassi in spazi", o: { find: "_", repl: " " } },
  { label: "Togli le parentesi e quello che contengono", o: { find: "\\s*(\\([^)]*\\)|\\[[^\\]]*\\])", repl: "", regex: true } },
  { label: "Tutto minuscolo", o: { kase: "lower" } },
  { label: "Iniziali Maiuscole", o: { kase: "title" } },
];

// what the file itself says (route media), for [exif_date], [camera], [artist]…: path → facts
const facts = new Map();
const MEDIA_TOKENS = /\[(exif_date|exif_time|camera|width|height|artist|album|title|track)\]/i;

const pad = (n, d) => String(n).padStart(d, "0");

/** `name` with the part that differs from `other` marked (what goes, or what comes). */
function marked(name, other, tag) {
  if (name === other) return esc(name);
  let a = 0;
  while (a < name.length && a < other.length && name[a] === other[a]) a++;
  let z = 0;
  while (z < name.length - a && z < other.length - a && name[name.length - 1 - z] === other[other.length - 1 - z]) z++;
  const mid = name.slice(a, name.length - z);
  return esc(name.slice(0, a)) + (mid ? `<${tag}>${esc(mid)}</${tag}>` : `<${tag} class="gap"></${tag}>`) + esc(name.slice(name.length - z));
}

function splitName(e) {
  const i = e.name.lastIndexOf(".");
  if (isDirLike(e) || i <= 0) return [e.name, ""];
  return [e.name.slice(0, i), e.name.slice(i + 1)];
}

/** What a media token gives for an item: "" when the file does not say. */
function mediaToken(k, e) {
  const m = facts.get(e.path) || {};
  // "2024:05:01 10:22:33" in the EXIF, "2024-05-01 10:22:33" here
  const [day, time] = (m.taken || "").split(" ");
  const clean = (v) => String(v ?? "").replace(/[/\\:*?"<>|]/g, "-").trim();
  switch (k) {
    case "exif_date": return day || "";
    case "exif_time": return (time || "").replaceAll(":", ".");
    case "camera": return clean(m.camera);
    case "width": return m.width ? String(m.width) : "";
    case "height": return m.height ? String(m.height) : "";
    case "track": return m.track ? pad(parseInt(m.track, 10) || 0, 2) : "";
    default: return clean(m[k]);
  }
}

/**
 * Fills a mask: [N] name, [E] extension, [C] counter, [D] date, [T] time, [P] folder; [N2-5] characters 2 to 5;
 * from the file itself [exif_date] [exif_time] [camera] [width] [height] [artist] [album] [title] [track].
 */
function fill(mask, e, i, o) {
  const [stem, ext] = splitName(e);
  const d = new Date(e.mtime * 1000);
  mask = mask.replace(new RegExp(MEDIA_TOKENS.source, "gi"), (all, k) => mediaToken(k.toLowerCase(), e));
  return mask.replace(/\[(N|E|C|D|T|P)(\d+)?(?:-(\d+))?\]/gi, (all, k, a, b) => {
    k = k.toUpperCase();
    let v;
    if (k === "N") v = stem;
    else if (k === "E") v = ext;
    else if (k === "C") v = pad(o.start + i * o.step, o.digits);
    else if ((k === "D" || k === "T") && noDate(e.mtime)) v = "";
    else if (k === "D") v = `${d.getFullYear()}-${pad(d.getMonth() + 1, 2)}-${pad(d.getDate(), 2)}`;
    else if (k === "T") v = `${pad(d.getHours(), 2)}.${pad(d.getMinutes(), 2)}.${pad(d.getSeconds(), 2)}`;
    else v = baseName(parentOf(e.path));
    if (a && (k === "N" || k === "E" || k === "P")) v = [...v].slice(+a - 1, b ? +b : +a).join("");
    return v;
  });
}

function changeCase(s, kase) {
  if (kase === "lower") return s.toLowerCase();
  if (kase === "upper") return s.toUpperCase();
  if (kase === "title") return s.toLowerCase().replace(/(^|[\s._\-([])(\p{L})/gu, (m, sep, c) => sep + c.toUpperCase());
  return s;
}

/** Each item's new name with the options `o`; throws on a broken regular expression. */
export function newNames(list, o) {
  let re = null;
  if (o.find) re = o.regex ? new RegExp(o.find, o.matchCase ? "g" : "gi") : new RegExp(o.find.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), o.matchCase ? "g" : "gi");
  return list.map((e, i) => {
    let stem = fill(o.name, e, i, o);
    let ext = isDirLike(e) ? "" : fill(o.ext, e, i, o);
    let name = ext ? `${stem}.${ext}` : stem;
    // plain text is put in as it is: "$&" and "$1" mean something in a regular expression only
    if (re) name = o.regex ? name.replace(re, o.repl) : name.replace(re, () => o.repl);
    // initials for the name, not for the extension (Report.Pdf)
    const dot = name.lastIndexOf(".");
    if (o.kase === "title" && !isDirLike(e) && dot > 0) return (changeCase(name.slice(0, dot), "title") + name.slice(dot)).trim();
    return changeCase(name, o.kase).trim();
  });
}

/**
 * Renames [old path, new name] pairs: on the NAS one request per folder,
 * swaps included; on a remote server one by one. Resolves the pairs done
 * and the errors.
 */
/** `shallowFirst`: the folders nearer the top go first, as an undo needs; otherwise the
 * deepest go first, so a folder renamed with things inside it does not move them away. */
export async function renameMany(pairs, { shallowFirst = false } = {}) {
  const done = [];
  const errors = [];
  const byDir = new Map();
  for (const [path, name] of pairs) {
    const dir = parentOf(path);
    if (!byDir.has(dir)) byDir.set(dir, []);
    byDir.get(dir).push([path, name]);
  }
  const depth = (p) => p.split("/").length;
  const dirs = [...byDir].sort(([a], [b]) => (shallowFirst ? depth(a) - depth(b) : depth(b) - depth(a)));
  for (const [dir, list] of dirs) {
    if (isRemote(dir)) {
      for (const [path, name] of list) {
        try {
          await api.rename(path, name);
          done.push([path, name]);
        } catch (err) {
          errors.push(`${baseName(path)}: ${err.message}`);
        }
      }
      continue;
    }
    try {
      const { results } = await api.renames(dir, list.map(([p, n]) => [baseName(p), n]));
      for (const r of results) {
        if (r.error) errors.push(`${r.from}: ${r.error}`);
        else done.push([joinPath(dir, r.from), r.to]);
      }
    } catch (err) {
      errors.push(err.message);
    }
  }
  renameFolderIcons(done);
  return { done, errors };
}

export function batchRename(app, pane, list) {
  facts.clear();
  const dlg = dialog(`
    <form method="dialog">
      <div class="dlg-head"><div class="dlg-icon">${svg("rename")}</div><h2>${esc(t("Rinomina {n}", { n: count(list.length, "elemento", "elementi", int) }))}</h2></div>
      <div class="dlg-body ren">
        <div class="ren-row ren-presets">
          <label class="field inline"><span>${t("Preimpostazioni")}</span><select class="input r-preset"></select></label>
          <button type="button" class="btn small r-save">${t("Salva…")}</button>
          <button type="button" class="btn small r-del" hidden>${t("Elimina")}</button>
        </div>
        <div class="ren-grid">
          <label class="field"><span>${t("Nome")}</span><input type="text" class="r-name" spellcheck="false" autocomplete="off"></label>
          <label class="field"><span>${t("Estensione")}</span><input type="text" class="r-ext" spellcheck="false" autocomplete="off"></label>
        </div>
        <div class="ren-tokens">${[["[N]", t("nome")], ["[N1-3]", t("caratteri 1–3 del nome")], ["[E]", t("estensione")], ["[C]", t("contatore")], ["[D]", t("data")], ["[T]", t("ora")], ["[P]", t("cartella")]].map(([k, l]) => `<button type="button" class="chip-btn" data-k="${k}" title="${esc(l)}">${k}</button>`).join("")}</div>
        <div class="ren-tokens">${[["[exif_date]", t("data dello scatto")], ["[exif_time]", t("ora dello scatto")], ["[camera]", t("fotocamera")], ["[width]", t("larghezza")], ["[height]", t("altezza")], ["[artist]", t("artista")], ["[album]", t("album")], ["[title]", t("titolo")], ["[track]", t("numero della traccia")]].map(([k, l]) => `<button type="button" class="chip-btn" data-k="${k}" title="${esc(l)}">${k}</button>`).join("")}</div>
        <div class="ren-grid">
          <label class="field"><span>${t("Cerca")}</span><input type="text" class="r-find" spellcheck="false" autocomplete="off"></label>
          <label class="field"><span>${t("Sostituisci con")}</span><input type="text" class="r-repl" spellcheck="false" autocomplete="off"></label>
        </div>
        <div class="ren-row">
          <label class="check"><input type="checkbox" class="r-regex"> ${t("Espressione regolare")}</label>
          <label class="check"><input type="checkbox" class="r-mcase"> ${t("Distingui maiuscole")}</label>
        </div>
        <div class="ren-row">
          <label class="field inline"><span>${t("Maiuscole")}</span><select class="input r-case">
            <option value="keep">${t("come sono")}</option><option value="lower">${t("minuscole")}</option><option value="upper">${t("MAIUSCOLE")}</option><option value="title">${t("Iniziali Maiuscole")}</option></select></label>
          <label class="field inline"><span>${t("Contatore da")}</span><input type="number" class="input r-start" min="0"></label>
          <label class="field inline"><span>${t("passo")}</span><input type="number" class="input r-step" min="1"></label>
          <label class="field inline"><span>${t("cifre")}</span><input type="number" class="input r-digits" min="1" max="9"></label>
        </div>
        <div class="ren-head"><span>${t("Prima")}</span><span></span><span>${t("Dopo")}</span></div>
        <div class="ren-list"></div>
        <div class="hint ren-sum" role="status"></div>
      </div>
      <div class="dlg-foot"><button type="button" class="btn r-reset">${t("Ripristina")}</button><span style="flex:1"></span><button type="button" class="btn cancel">${t("Annulla")}</button><button class="btn primary">${t("Rinomina")}</button></div>
    </form>`, { wide: true, cls: "rename-dlg" });
  const q = (s) => dlg.querySelector(s);
  const fields = {
    name: q(".r-name"), ext: q(".r-ext"), find: q(".r-find"), repl: q(".r-repl"), regex: q(".r-regex"), matchCase: q(".r-mcase"),
    kase: q(".r-case"), start: q(".r-start"), step: q(".r-step"), digits: q(".r-digits"),
  };
  const put = (o) => {
    for (const [k, el] of Object.entries(fields)) {
      if (el.type === "checkbox") el.checked = !!o[k];
      else el.value = o[k];
      if (el.nextElementSibling?.classList.contains("ren-spaces")) spaces(el);
    }
  };
  const read = () => {
    const o = {};
    for (const [k, el] of Object.entries(fields)) o[k] = el.type === "checkbox" ? el.checked : el.type === "number" ? Math.max(0, +el.value || 0) : el.value;
    o.step = o.step || 1;
    o.digits = Math.min(9, Math.max(1, o.digits || 1));
    return o;
  };
  // a field of spaces alone looks empty: it says what it holds
  for (const el of [fields.name, fields.ext, fields.find, fields.repl]) {
    const note = document.createElement("small");
    note.className = "ren-spaces";
    el.after(note);
    el.addEventListener("input", () => spaces(el));
  }
  const spaces = (el) => {
    const n = /^ +$/.test(el.value) ? el.value.length : 0;
    el.nextElementSibling.textContent = n ? tn(n, "uno spazio", "{n} spazi", { n }) : "";
  };
  const presetSel = q(".r-preset");
  const fillPresets = (pick = "") => {
    const own = prefs.renamePresets || [];
    presetSel.innerHTML = `<option value="">${esc(t("—"))}</option>`
      + `<optgroup label="${esc(t("Predefinite"))}">${PRESETS.map((p, i) => `<option value="p${i}">${esc(t(p.label))}</option>`).join("")}</optgroup>`
      + (own.length ? `<optgroup label="${esc(t("Salvate"))}">${own.map((p, i) => `<option value="s${i}">${esc(p.name)}</option>`).join("")}</optgroup>` : "");
    presetSel.value = pick;
    q(".r-del").hidden = !pick.startsWith("s");
  };
  fillPresets();
  presetSel.onchange = () => {
    const v = presetSel.value;
    q(".r-del").hidden = !v.startsWith("s");
    if (!v) return;
    const o = v.startsWith("p") ? { ...BLANK, ...PRESETS[+v.slice(1)].o } : { ...BLANK, ...(prefs.renamePresets || [])[+v.slice(1)]?.o };
    put(o);
    update();
  };
  q(".r-save").onclick = async () => {
    const name = await promptBox({ title: t("Salva la preimpostazione"), label: t("Nome"), icon: "rename", note: t("Una con lo stesso nome viene sostituita.") });
    if (!name?.trim()) return;
    const own = (prefs.renamePresets || []).filter((p) => p.name !== name.trim());
    own.push({ name: name.trim(), o: read() });
    own.sort((a, b) => a.name.localeCompare(b.name));
    save({ renamePresets: own });
    fillPresets("s" + own.findIndex((p) => p.name === name.trim()));
  };
  q(".r-del").onclick = async () => {
    const own = prefs.renamePresets || [];
    const p = own[+presetSel.value.slice(1)];
    if (!p || !(await confirmBox({ title: t("Eliminare la preimpostazione?"), message: esc(p.name), ok: t("Elimina"), danger: true, icon: "trash" }))) return;
    save({ renamePresets: own.filter((x) => x !== p) });
    fillPresets();
  };
  put(last);
  let focused = fields.name;
  for (const el of [fields.name, fields.ext, fields.find, fields.repl]) el.addEventListener("focus", () => (focused = el));
  dlg.querySelectorAll(".ren-tokens button").forEach((b) => (b.onclick = () => {
    const el = focused === fields.find || focused === fields.repl ? fields.name : focused;
    const [a, z] = [el.selectionStart ?? el.value.length, el.selectionEnd ?? el.value.length];
    el.value = el.value.slice(0, a) + b.dataset.k + el.value.slice(z);
    el.focus();
    el.setSelectionRange(a + b.dataset.k.length, a + b.dataset.k.length);
    update();
  }));
  const listEl = q(".ren-list");
  const sum = q(".ren-sum");
  const ok = q(".btn.primary");
  let plan = [];
  let reading = null;
  /** The pictures' and songs' own data, read once when a mask asks for it. */
  const needFacts = () => {
    const o = read();
    if (!MEDIA_TOKENS.test(o.name + o.ext) || reading) return false;
    const want = list.filter((e) => !isDirLike(e) && !facts.has(e.path) && !isRemote(e.path));
    if (!want.length) return false;
    reading = (async () => {
      let next = 0;
      const one = async () => {
        while (next < want.length) {
          const e = want[next++];
          facts.set(e.path, await api.media(e.path).catch(() => ({})));
        }
      };
      await Promise.all([one(), one(), one(), one()]);
      reading = null;
      if (dlg.open) update();
    })();
    return true;
  };
  const update = () => {
    let names;
    if (needFacts() || reading) {
      sum.style.color = "";
      sum.textContent = t("Lettura dei dati dei file…");
      ok.disabled = true;
      return;
    }
    sum.style.color = "";
    try {
      names = newNames(list, read());
    } catch {
      sum.textContent = t("Espressione regolare non valida");
      sum.style.color = "var(--crit)";
      ok.disabled = true;
      return;
    }
    // what each new name would clash with: another new name, or a name staying in the folder
    const olds = new Set(list.map((e) => e.path));
    const spread = new Set(list.map((e) => parentOf(e.path))).size > 1;
    const relDir = (e) => parentOf(e.path).slice(pane.path === "/" ? 1 : pane.path.length + 1) || ".";
    const staying = new Set(pane.visible.filter((e) => !olds.has(e.path)).map((e) => `${parentOf(e.path)}/${e.name}`));
    const tally = new Map();
    names.forEach((n, i) => {
      const k = `${parentOf(list[i].path)}/${n}`;
      tally.set(k, (tally.get(k) || 0) + 1);
    });
    const remote = list.some((e) => isRemote(e.path));
    const oldNames = new Set(list.map((e) => `${parentOf(e.path)}/${e.name}`));
    plan = list.map((e, i) => {
      const n = names[i];
      const k = `${parentOf(e.path)}/${n}`;
      let problem = "";
      if (!n || n === "." || n === ".." || n.includes("/")) problem = t("Nome non valido");
      else if (new TextEncoder().encode(n).length > 255) problem = t("Nome troppo lungo");
      else if (tally.get(k) > 1) problem = t("Nome doppio");
      else if (staying.has(k)) problem = t("Esiste già");
      else if (remote && n !== e.name && oldNames.has(k)) problem = t("Su un server remoto i nomi non si scambiano");
      return { e, name: n, problem, same: n === e.name };
    });
    const shown = plan.slice(0, 500);
    // items of several folders (opened in place): each says which folder it is in
    const where = (e) => (spread ? `<span class="ren-dir">${esc(relDir(e))}/</span>` : "");
    listEl.innerHTML = shown.map((p) => `<div class="ren-item ${p.problem ? "bad" : p.same ? "same" : ""}"><span title="${esc(p.e.path)}">${where(p.e)}${marked(p.e.name, p.name, "del")}</span><span>→</span><span title="${esc(p.problem || p.name)}">${marked(p.name, p.e.name, "ins")}${p.problem ? ` <em>${esc(p.problem)}</em>` : ""}</span></div>`).join("")
      + (plan.length > shown.length ? `<div class="ren-item same"><span>… ${esc(t("e altri {n}", { n: int(plan.length - shown.length) }))}</span></div>` : "");
    const bad = plan.filter((p) => p.problem).length;
    const changing = plan.filter((p) => !p.same && !p.problem).length;
    sum.textContent = bad ? t("{n} da sistemare prima di rinominare", { n: int(bad) }) : changing ? count(changing, "nome cambia", "nomi cambiano", int) : t("Nessun nome cambia");
    if (bad) sum.style.color = "var(--crit)";
    ok.disabled = !!bad || !changing;
  };
  dlg.querySelectorAll("input, select").forEach((el) => el.addEventListener("input", update));
  q(".r-reset").onclick = () => {
    put({ name: "[N]", ext: "[E]", find: "", repl: "", regex: false, matchCase: false, kase: "keep", start: 1, step: 1, digits: 2 });
    update();
  };
  q(".cancel").onclick = () => dlg.close();
  update();
  fields.name.focus();
  fields.name.select();
  q("form").onsubmit = async (ev) => {
    ev.preventDefault();
    if (ok.disabled) return;
    last = read();
    ok.disabled = true;
    const pairs = plan.filter((p) => !p.same).map((p) => [p.e.path, p.name]);
    const { done, errors } = await renameMany(pairs);
    dlg.close();
    if (done.length) recordRename(done, t("Rinomina {n}", { n: count(done.length, "elemento", "elementi", int) }));
    app.renamedPaths(done);
    app.refreshFolders([...new Set(pairs.map(([p]) => parentOf(p)))]);
    if (pane.search) pane.reload();
    if (errors.length) errorToast(new Error(tn(errors.length, "{n} non rinominato: {e}", "{n} non rinominati: {e}", { n: int(errors.length), e: errors.slice(0, 3).join("; ") + (errors.length > 3 ? "…" : "") })));
    else toast(count(done.length, "elemento rinominato", "elementi rinominati", int));
  };
}
