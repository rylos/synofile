// The permissions of items on an SFTP server: only the boxes touched
// change, each item keeps the rest of its own.

import { dialog } from "./ui.js";
import { svg } from "./icons.js";
import { t, count } from "./i18n.js";
import { esc, int, isDirLike } from "./format.js";
import * as transfers from "./transfers.js";

const SPECIAL = [["setuid", 0o4000], ["setgid", 0o2000], ["sticky", 0o1000]];

export function changeModes(list) {
  const WHO = [[t("Proprietario"), 6], [t("Gruppo"), 3], [t("Altri"), 0]];
  const WHAT = [[t("Lettura"), 4], [t("Scrittura"), 2], [t("Esecuzione"), 1]];
  const bits = [...WHO.flatMap(([, s]) => WHAT.map(([, b]) => b << s)), ...SPECIAL.map(([, b]) => b)];
  // true, false, or null where the items differ
  const now = new Map(bits.map((b) => {
    const on = list.filter((e) => e.mode & b).length;
    return [b, on === list.length ? true : on ? null : false];
  }));
  let mask = 0;
  const box = (b, label) => `<input type="checkbox" data-b="${b}" aria-label="${esc(label)}">`;
  const dlg = dialog(`
    <form method="dialog">
      <div class="dlg-head"><div class="dlg-icon">${svg("shield")}</div><h2>${list.length === 1 ? t("Permessi di «{x}»", { x: esc(list[0].name) }) : t("Permessi di {n}", { n: count(list.length, "elemento", "elementi", int) })}</h2></div>
      <div class="dlg-body">
        <table class="modes"><tr><th></th>${WHAT.map(([l]) => `<th>${esc(l)}</th>`).join("")}</tr>
          ${WHO.map(([who, s]) => `<tr><th>${esc(who)}</th>${WHAT.map(([l, b]) => `<td>${box(b << s, `${who}: ${l}`)}</td>`).join("")}</tr>`).join("")}
          <tr><th>${esc(t("Speciali"))}</th>${SPECIAL.map(([l, b]) => `<td><label>${box(b, l)} ${l}</label></td>`).join("")}</tr></table>
        <label class="modes-octal">${esc(t("In cifre"))} <input type="text" class="octal" maxlength="4" inputmode="numeric" spellcheck="false" autocomplete="off" placeholder="—"></label>
        ${list.some(isDirLike) ? `<label class="check"><input type="checkbox" class="deep"> ${esc(t("Anche tutto il contenuto delle cartelle"))}</label>
        <div class="hint deep-hint" hidden>${esc(t("Dentro le cartelle, l'esecuzione si aggiunge alle cartelle e ai file che l'hanno già."))}</div>` : ""}
        <div class="hint">${esc(t("Cambia solo ciò che tocchi: il resto di ogni elemento rimane com'è."))}</div>
      </div>
      <div class="dlg-foot"><button type="button" class="btn cancel">${t("Annulla")}</button><button class="btn primary">${esc(t("Applica"))}</button></div>
    </form>`);
  const octal = dlg.querySelector(".octal");
  const deep = dlg.querySelector(".deep");
  const ok = dlg.querySelector(".btn.primary");
  const show = (typing) => {
    for (const el of dlg.querySelectorAll("[data-b]")) {
      const v = now.get(+el.dataset.b);
      el.checked = v === true;
      el.indeterminate = v === null;
    }
    const mixed = [...now.values()].includes(null);
    if (!typing) octal.value = mixed ? "" : bits.reduce((n, b) => n | (now.get(b) ? b : 0), 0).toString(8).padStart(3, "0");
    ok.disabled = !mask || (typing && !/^[0-7]{3,4}$/.test(octal.value));
  };
  dlg.querySelector(".modes").onchange = (e) => {
    const b = +e.target.dataset.b;
    now.set(b, e.target.checked);
    mask |= b;
    show();
  };
  octal.oninput = () => {
    if (/^[0-7]{3,4}$/.test(octal.value)) {
      const v = parseInt(octal.value, 8);
      // three digits say nothing of the special ones
      for (const b of bits) if (b < 0o1000 || octal.value.length === 4) {
        now.set(b, !!(v & b));
        mask |= b;
      }
    }
    show(true);
  };
  if (deep) deep.onchange = () => (dlg.querySelector(".deep-hint").hidden = !deep.checked);
  dlg.querySelector(".cancel").onclick = () => dlg.close();
  dlg.querySelector("form").onsubmit = () => {
    const set = bits.reduce((n, b) => n | (mask & b && now.get(b) ? b : 0), 0);
    transfers.start({ op: "perms", sources: list.map((e) => e.path), mode: { mask, bits: set, deep: !!deep?.checked } });
  };
  show();
}
