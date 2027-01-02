// The settings dialog: look, list, behaviour, transfers, keys.

import { prefs, save, DEFAULTS } from "./prefs.js";
import { t } from "./i18n.js";
import { svg } from "./icons.js";
import { dialog, $, h, pickFolder } from "./ui.js";
import { esc } from "./format.js";

const SECTIONS = [
  ["look", "palette", "Aspetto"],
  ["list", "list", "Elenco"],
  ["behaviour", "settings", "Comportamento"],
  ["transfers", "transfers", "Trasferimenti"],
  ["keys", "keyboard", "Scorciatoie"],
];

export const KEYS = [
  ["Ctrl+T", "Nuova scheda"], ["Ctrl+W", "Chiudi scheda"], ["Alt+\\ / Alt+Shift+\\", "Schede nell'ordine d'uso (tieni Alt per scegliere; \\ è il tasto a sinistra di 1)"],
  ["Alt+PgGiù / Alt+PgSu", "Scheda successiva / precedente nella barra"], ["Ctrl+Shift+L", "Blocca la navigazione: l'altro pannello segue"], ["Alt+1…9", "Vai alla scheda"], ["Ctrl+Shift+T", "Riapri scheda chiusa"],
  ["F3", "Doppio pannello"], ["Tab", "Altro pannello (con il doppio pannello)"], ["F5 / F6", "Copia / sposta nell'altro pannello"], ["Shift+F5 / Shift+F6", "Copia / sposta con verifica"], ["Ctrl+Shift+V", "Incolla con verifica"],
  ["Invio", "Apri"], ["Backspace / Alt+↑", "Cartella superiore"], ["Alt+← / Alt+→", "Indietro / avanti"],
  ["Spazio", "Anteprima rapida"], ["Ctrl+I", "Pannello informazioni"], ["Ctrl+H", "Mostra o nascondi i file nascosti"],
  ["Ctrl+L", "Scrivi un percorso"], ["/", "Filtro fuzzy della cartella"], ["Ctrl+F", "Cerca nelle sottocartelle"], ["Ctrl+Alt+F", "Ricerca avanzata"],
  ["Ctrl+Invio", "Nel filtro: seleziona i risultati"], ["Spazio / K, M, J / L, F", "Nell'anteprima di un video: pausa, muto, −10 / +10 s, schermo intero"],
  ["Ctrl+1 / Ctrl+2 / Ctrl+3", "Elenco / griglia / colonne"], ["Ctrl+B", "Barra laterale"], ["Ctrl+R", "Aggiorna"],
  ["Ctrl+C / Ctrl+X / Ctrl+V", "Copia / taglia / incolla"], ["Ctrl+A", "Seleziona tutto"], ["Ctrl+Shift+I", "Inverti selezione"], ["+ / −", "Seleziona o deseleziona per modello"], ["Ctrl+Z", "Annulla l'ultima rinomina, cartella nuova, spostamento o copia"], ["Ctrl+Y / Ctrl+Shift+Z", "Ripeti ciò che hai annullato"], ["Ctrl+Shift+F", "Vista piatta: tutti i file delle sottocartelle"], ["Ctrl+Shift+D", "Seleziona le differenze tra i due pannelli"],
  ["Insert", "Seleziona e vai avanti"], ["F2", "Rinomina"], ["Ctrl+Shift+N", "Nuova cartella"],
  ["Canc", "Sposta nel cestino"], ["Shift+Canc", "Elimina definitivamente"], ["Ctrl+D", "Aggiungi ai preferiti"],
  ["Ctrl+Shift+C", "Copia percorso"], ["Ctrl+U", "Carica file"], ["Ctrl+J", "Trasferimenti"], ["Ctrl+,", "Impostazioni"],
  ["Lettere", "Salta al nome che inizia così"], ["j k h l, gg, G", "Tasti Vim (se attivi)"],
];

function row(label, hint, control) {
  return `<div class="set-row"><div class="lbl"><span>${t(label)}</span>${hint ? `<small>${t(hint)}</small>` : ""}</div>${control}</div>`;
}
const sw = (key) => `<label class="switch"><input type="checkbox" data-k="${key}" ${getK(key) ? "checked" : ""}><span></span></label>`;
const sel = (key, options) =>
  `<select class="input" data-k="${key}">${options.map(([v, l]) => `<option value="${v}" ${String(getK(key)) === String(v) ? "selected" : ""}>${t(l)}</option>`).join("")}</select>`;

function getK(key) {
  return key.split(".").reduce((o, k) => o?.[k], prefs);
}
function setK(key, value) {
  const parts = key.split(".");
  if (parts.length === 1) return save({ [key]: value });
  const top = { ...prefs[parts[0]], [parts[1]]: value };
  save({ [parts[0]]: top });
}

function body(section) {
  switch (section) {
    case "look":
      return (
        row("Tema", "", sel("theme", [["dark", "Scuro"], ["light", "Chiaro"], ["system", "Come il sistema"]])) +
        row("Icone dei file", "Le icone di eza (Nerd Font), per tipo e per nome", sw("icons")) +
        row("Colori dei nomi", "I colori di eza: cartelle blu, immagini viola, archivi rossi…", sw("colors")) +
        row("Cartelle di sistema in grigio", "#recycle, #snapshot, $RECYCLE.BIN, lost+found… Un colore dato a mano resta", sw("greySystem")) +
        row("Colonne in stile ll", "Permessi, dimensioni e date colorati come in eza -l", sw("llColumns")) +
        row("Dimensione del testo", "", sel("size", [["small", "Piccola"], ["normal", "Normale"], ["large", "Grande"]])) +
        row("Densità delle righe", "", sel("density", [["compact", "Compatta"], ["normal", "Normale"]]))
      );
    case "list":
      return (
        row("Cartelle prima", "Come eza --group-directories-first", sw("foldersFirst")) +
        row("Cartelle espandibili", "Nella vista dettagli una freccia apre la cartella sul posto (→ apre, ← chiude)", sw("expandFolders")) +
        row("Mostra i file nascosti", "Quelli che iniziano con un punto (Ctrl+H)", sw("showHidden")) +
        row("File nascosti in fondo", "Quando sono visibili, dopo gli altri", sw("hiddenLast")) +
        row("Mostra i preferiti", "La sezione Preferiti della barra laterale; restano salvati anche se nascosti", sw("showFavorites")) +
        row("Nomi dei volumi", "Quelli dati in Storage Manager (es. «HDD»), altrimenti «Volume 1»", sw("volumeNames")) +
        row("Ricorda vista e ordinamento per cartella", "Altrimenti valgono gli ultimi usati, per tutte", sw("perFolder")) +
        row("Evidenzia le date di oggi", "Nella colonna Modificato", sw("todayHighlight")) +
        row("Dimensioni binarie", "KiB, MiB, GiB (1024) invece di KB, MB, GB (1000)", sw("binarySizes")) +
        row("Date relative", "«3 h fa» invece di «29 ott 21:45»", sw("relativeDates")) +
        row("Date sempre complete", "Giorno, mese, anno e ora per ogni file («7 apr 2026 10:00»), invece dell'ora per gli ultimi sei mesi e dell'anno per i più vecchi", sw("fullDates")) +
        row("Colonna Permessi", "", sw("columns.mode")) +
        row("Colonna Proprietario", "", sw("columns.owner")) +
        row("Colonna Dimensione", "", sw("columns.size")) +
        row("Colonna Modificato", "", sw("columns.mtime")) +
        row("Colonna Tipo", "", sw("columns.kind")) +
        row("Colonna Creato", "Quando l'elemento è stato creato", sw("columns.btime")) +
        row("Colonna Ultimo accesso", "L'ultima lettura del file, se il volume la registra", sw("columns.atime")) +
        row("Colonna Risoluzione", "Larghezza × altezza di foto e video", sw("columns.res")) +
        row("Colonna Durata", "Di video e brani", sw("columns.dur"))
      );
    case "behaviour":
      return (
        row("Apri con un clic", "Altrimenti con il doppio clic", sw("singleClick")) +
        row("Tasti Vim", "j/k per scorrere, h per salire, l per aprire, gg e G", sw("vimKeys")) +
        row("Conferma prima di eliminare", "", sw("confirmDelete")) +
        row("All'avvio apri", "", sel("startIn", [["last", "Le ultime schede"], ["shares", "Cartelle condivise"], ["folder", "La cartella scelta"]])) +
        row("Nuove schede in", "Ctrl+T e il + della barra delle schede", sel("newTabIn", [["current", "Cartella corrente"], ["shares", "Cartelle condivise"], ["folder", "La cartella scelta"]])) +
        row("Cartella scelta", "", `<button class="btn small pick-start">${prefs.startFolder ? `<span style="font-family:var(--mono)">${esc(prefs.startFolder)}</span>` : t("Scegli…")}</button>`)
      );
    case "transfers":
      return (
        row("Se un elemento esiste già", "La scelta di partenza per copie, spostamenti e caricamenti", sel("conflict", [["ask", "Chiedi"], ["rename", "Mantieni entrambi"], ["skip", "Salta"], ["overwrite", "Sovrascrivi"], ["newer", "Sovrascrivi se più recente"]])) +
        row("Limite di velocità", "Si cambia anche durante il trasferimento", sel("limit", [[0, "Nessuno"], [10, "10 MiB/s"], [25, "25 MiB/s"], [50, "50 MiB/s"], [100, "100 MiB/s"], [200, "200 MiB/s"]])) +
        row("Apri il dialogo all'avvio", "Altrimenti il trasferimento parte in background", sw("openDialog")) +
        row("Chiudi la finestra del trasferimento alla fine", "Se la copia finisce senza errori; ogni finestra ha anche la sua casella", sw("closeAtEnd")) +
        row("Notifica del browser alla fine", "Quando la pagina non è in primo piano", sw("notify")) +
        row("Icona nella barra di DSM", "Accanto alle icone di DSM in alto a destra, mentre ci sono trasferimenti attivi o in pausa", sw("dsmTray"))
      );
    case "keys":
      return `<table class="keys">${KEYS.map(([k, d]) => `<tr><td>${k.split(" / ").map((x) => x.split("+").map((p) => `<kbd>${t(p)}</kbd>`).join("+")).join(" / ")}</td><td>${t(d)}</td></tr>`).join("")}</table>`;
  }
  return "";
}

const GITHUB_MARK = '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.01 8.01 0 0 0 16 8c0-4.42-3.58-8-8-8z"/></svg>';

/** Version and author, quiet, at the foot of the settings' sections; the version opens "About". */
function credits() {
  const version = window.synofile?.version;
  return `<div class="credits">${/^\d/.test(version || "") ? `<button class="about-open" title="${t("Informazioni su SynoFile")}">v${version}</button>` : ""}
    <div class="author">Marco Ziliani<a href="https://github.com/rylos" target="_blank" rel="noopener" title="GitHub">${GITHUB_MARK}</a></div></div>`;
}

const REPO = "https://github.com/rylos/synofile";
/** (name, role, GitHub profile) */
const AUTHORS = () => [["Marco Ziliani", t("Autore e manutentore"), "https://github.com/rylos"]];

/** "About SynoFile": name and version, what it is, authors, links. Names and the copyright line stay as they are in every language. */
export function openAbout() {
  const version = window.synofile?.version;
  const link = (href, label, icon) =>
    `<a class="about-row-link" href="${href}" target="_blank" rel="noopener noreferrer">${icon === "github" ? GITHUB_MARK : svg(icon)}<span>${label}</span>${svg("external")}</a>`;
  const dlg = dialog(`
    <div class="dlg-head"><div class="dlg-icon">${svg("info")}</div><h2>${t("Informazioni su SynoFile")}</h2><button class="icon-btn x">${svg("close")}</button></div>
    <div class="dlg-body about">
      <div class="about-head">
        <img class="about-logo" src="images/icon_256.png" alt="" width="48" height="48">
        <div><div class="about-name">SynoFile</div>${/^\d/.test(version || "") ? `<div class="about-version">${t("Versione {version}", { version })}</div>` : ""}</div>
      </div>
      <p>${t("Software libero con licenza MIT: gratis per tutti, aziende comprese, con tutte le funzioni.")}</p>
      <p class="about-copy">© 2026 Marco Ziliani</p>
      <div class="about-section">
        <div class="about-subtitle">${t("Autori")}</div>
        ${AUTHORS().map(([name, role, profile]) => `<div class="about-person"><div><div class="about-person-name">${name}</div><div class="about-person-role">${role}</div></div>
          <a class="icon-btn" href="${profile}" target="_blank" rel="noopener noreferrer" title="${profile}" aria-label="${profile}">${GITHUB_MARK}</a></div>`).join("")}
        <div class="about-person"><div class="about-person-role">${t("E tutti quelli che mandano correzioni, traduzioni e idee su GitHub.")}</div></div>
      </div>
      <div class="about-links">
        ${link(REPO, t("Progetto su GitHub"), "github")}
        ${link(`${REPO}/graphs/contributors`, t("Contributori"), "users")}
        ${link(`${REPO}/issues`, t("Segnala un problema o proponi un'idea"), "alert")}
        ${link(`${REPO}/blob/main/LICENSE`, t("Licenza (MIT)"), "file")}
      </div>
    </div>
    <div class="dlg-foot"><button class="btn primary ok">${t("Chiudi")}</button></div>`, { cls: "about-dlg" });
  $(".x", dlg).onclick = $(".ok", dlg).onclick = () => dlg.close();
  $(".ok", dlg).focus();
}

export function openSettings(start = "look") {
  const dlg = dialog(`
    <div class="dlg-head"><div class="dlg-icon">${svg("settings")}</div><h2>${t("Impostazioni")}</h2><button class="icon-btn x">${svg("close")}</button></div>
    <div class="settings"><nav>${SECTIONS.map(([k, i, l]) => `<button data-s="${k}">${svg(i)} ${t(l)}</button>`).join("")}${credits()}</nav><section></section></div>
    <div class="dlg-foot"><div class="left"><button class="btn ghost reset">${t("Ripristina predefiniti")}</button></div><button class="btn primary ok">${t("Fatto")}</button></div>`, { wide: true });
  const section = $("section", dlg);
  const about = $(".about-open", dlg);
  if (about) about.onclick = () => openAbout();
  const show = (s) => {
    dlg.querySelectorAll("nav button[data-s]").forEach((b) => b.classList.toggle("on", b.dataset.s === s));
    section.innerHTML = body(s);
    section.querySelectorAll("[data-k]").forEach((input) => {
      input.onchange = () => {
        const v = input.type === "checkbox" ? input.checked : input.dataset.k === "limit" ? +input.value : input.value;
        setK(input.dataset.k, v);
        if (input.dataset.k === "notify" && v && "Notification" in window) Notification.requestPermission();
      };
    });
    const pick = $(".pick-start", section);
    if (pick) {
      pick.onclick = async () => {
        const path = await pickFolder({ title: t("Cartella scelta"), start: prefs.startFolder || "/", ok: t("Usa questa cartella") });
        if (!path) return;
        save({ startFolder: path });
        show(s);
      };
    }
  };
  dlg.querySelectorAll("nav button[data-s]").forEach((b) => (b.onclick = () => show(b.dataset.s)));
  $(".x", dlg).onclick = () => dlg.close();
  $(".ok", dlg).onclick = () => dlg.close();
  $(".reset", dlg).onclick = () => {
    // what the user made is no setting: it stays
    const { favorites, tabs, folderIcons, folderPairs, savedSearches, renamePresets, layouts } = prefs;
    const keep = { favorites, tabs, folderIcons, folderPairs, savedSearches, renamePresets, layouts };
    save({ ...structuredClone(DEFAULTS), ...keep });
    show(dlg.querySelector("nav .on")?.dataset.s || "look");
  };
  show(start);
}
