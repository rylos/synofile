// The context menu of the panes and the menus of their toolbar.
// Methods of App (main.js).

import { sharePermissions } from "./perms.js";
import { changeModes } from "./modes.js";
import { prefs, save } from "./prefs.js";
import { t, count } from "./i18n.js";
import { int, parentOf, baseName, isDirLike } from "./format.js";
import { isArchive, archiveStem, isDsmFolder } from "./icons.js";
import { isBrowsable } from "./archive.js";
import { openMenu, copyText, toast } from "./ui.js";
import { openSettings, openAbout } from "./settings.js";
import { isRemote } from "./conns.js";
import { selectByPattern, selectDifferences } from "./select.js";
import { undo, undoLabel, redo, redoLabel } from "./undo.js";
import { findDuplicates } from "./dupes.js";
import { syncFolders } from "./sync.js";
import { GROUPS } from "./pane.js";
import { advancedSearch } from "./advsearch.js";

export const menuMethods = {
  contextMenu(pane, entry, x, y) {
    const list = pane.targets();
    const many = list.length > 1;
    const atRoot = pane.path === "/";
    const canPaste = this.clipboard && !atRoot;
    const remote = isRemote(pane.path);
    if (!entry) {
      const atRootOrRo = atRoot || !!pane.archive;
      return openMenu(x, y, [
        !atRootOrRo && { label: t("Nuova cartella"), icon: "folderPlus", key: "Ctrl+Shift+N", action: () => this.newFolder(pane) },
        !atRootOrRo && { label: t("Carica file…"), icon: "upload", key: "Ctrl+U", action: () => this.pickUpload("files", pane) },
        !atRootOrRo && { label: t("Carica cartella…"), icon: "upload", action: () => this.pickUpload("folder", pane) },
        canPaste && !pane.archive && "-",
        canPaste && !pane.archive && { label: t(this.clipboard.op === "cut" ? "Incolla (sposta {n})" : "Incolla ({n})", { n: this.clipboard.paths.length }), icon: "paste", key: "Ctrl+V", action: () => this.paste(pane) },
        canPaste && !pane.archive && { label: t(this.clipboard.op === "cut" ? "Incolla con verifica (sposta {n})" : "Incolla con verifica ({n})", { n: this.clipboard.paths.length }), icon: "shield", key: "Ctrl+Shift+V", action: () => this.paste(pane, pane.path, true) },
        "-",
        { label: t("Seleziona tutto"), key: "Ctrl+A", action: () => pane.selectAll() },
        { label: prefs.showHidden ? t("Nascondi i file nascosti") : t("Mostra i file nascosti"), icon: prefs.showHidden ? "eyeOff" : "eye", key: "Ctrl+H", action: () => this.toggleHidden() },
        { label: t("Calcola dimensione delle cartelle"), icon: "drive", action: () => this.computeSizes(pane, pane.visible) },
        pane.path !== "/" && !pane.archive && !remote && { label: t("Trova duplicati…"), icon: "copy", action: () => findDuplicates(this, pane.path) },
        this.isSplit() && { label: t("Sincronizza le cartelle…"), icon: "refresh", action: () => this.startSync() },
      pane.path !== "/" && !pane.archive && !remote && { label: t("Analisi spazio"), icon: "pie", action: () => this.analyseSpace(pane.path) },
        "-",
        !atRoot && { label: t("Copia percorso della cartella"), icon: "link", action: () => copyText(this.displayPath(pane.path)) },
        !atRoot && { label: t("Aggiungi ai preferiti"), icon: "star", key: "Ctrl+D", action: () => this.toggleFavorite(pane.path) },
        !atRootOrRo && !remote && { label: t("Apri in File Station"), icon: "external", action: () => this.fileStation(pane.path) },
        { label: t("Aggiorna"), icon: "refresh", key: "F5", action: () => pane.reload() },
        baseName(pane.path) === "#recycle" && !remote && "-",
        baseName(pane.path) === "#recycle" && !remote && { label: t("Svuota il Cestino"), icon: "trash", danger: true, action: () => this.emptyBin(pane.path) },
      ]);
    }
    const dir = isDirLike(entry);
    const share = !!entry.share;
    // a recycle bin is emptied, not thrown away
    const bin = list.some((e) => e.full !== undefined);
    // a snapshot, or a folder inside one: what is there stays
    // (and DSM's own folders: #snapshot, #recycle…)
    const fixed = pane.writable === false || list.some((e) => e.readonly || isDsmFolder(e));
    const shareObj = share ? this.shares.find((s) => "/" + s.name === entry.path) : null;
    const other = this.other();
    // inside an archive: read-only, and folders come out by copying
    const ro = !!pane.archive;
    const enter = !many && !ro && isBrowsable(entry);
    openMenu(x, y, [
      many ? { title: count(list.length, "elemento selezionato", "elementi selezionati", int) } : null,
      !many && { label: dir || enter ? t("Apri") : t("Anteprima"), icon: dir || enter ? "forward" : "eye", key: dir || enter ? "Invio" : "Spazio", action: () => this.open(pane, entry) },
      !many && pane.search && { label: t("Mostra nella cartella"), icon: "folder", action: () => pane.go(parentOf(entry.path), { select: entry.path }) },
      enter && { label: t("Apri in una nuova scheda"), icon: "plus", action: () => this.newTab(entry.path) },
      !many && dir && { label: t("Apri in una nuova scheda"), icon: "plus", key: "Ctrl+Invio", action: () => this.newTab(entry.path) },
      !many && dir && other && { label: t("Apri nell'altro pannello"), icon: "split", action: () => other.go(entry.path) },
      !many && this.editable(pane, entry) && { label: t("Modifica"), icon: "rename", key: "F4", action: () => this.edit(pane, entry) },
      (!ro || (!many && !dir)) && { label: many || dir ? t("Scarica (.zip)") : t("Scarica"), icon: "download", action: () => this.download(list) },
      "-",
      !share && !ro && !fixed && { label: t("Taglia"), icon: "cut", key: "Ctrl+X", action: () => this.setClipboard("cut", pane) },
      !share && { label: t("Copia"), icon: "copy", key: "Ctrl+C", action: () => this.setClipboard("copy", pane) },
      dir && canPaste && !many && !ro && { label: t("Incolla dentro"), icon: "paste", action: () => this.paste(pane, entry.path) },
      "-",
      !share && { label: t("Copia in…"), icon: "copy", key: other ? "F5" : "", action: () => (other ? this.toOtherPane("copy") : this.copyTo(pane, "copy")) },
      !share && !ro && !fixed && { label: t("Sposta in…"), icon: "move", key: other ? "F6" : "", action: () => (other ? this.toOtherPane("move") : this.copyTo(pane, "move")) },
      !share && { label: t("Copia con verifica in…"), icon: "shield", key: "Shift+F5", action: () => (other ? this.toOtherPane("copy", true) : this.copyTo(pane, "copy", true)) },
      !share && !ro && !fixed && { label: t("Sposta con verifica in…"), icon: "shield", key: "Shift+F6", action: () => (other ? this.toOtherPane("move", true) : this.copyTo(pane, "move", true)) },
      !share && other && { label: t("Scegli cartella…"), icon: "move", action: () => this.copyTo(pane, "copy") },
      "-",
      !many && !share && !ro && !fixed && { label: t("Rinomina"), icon: "rename", key: "F2", action: () => this.renamePrompt(pane, entry) },
      many && !share && !ro && !bin && pane.writable !== false && { label: t("Rinomina {n}…", { n: count(list.length, "elemento", "elementi", int) }), icon: "rename", key: "F2", action: () => this.renameMany(pane, list) },
      !share && !ro && !remote && { label: t("Comprimi…"), icon: "archive", action: () => this.compress(pane) },
      !many && !ro && !remote && isArchive(entry) && { label: t("Estrai in «{x}»", { x: archiveStem(entry.name) }), icon: "archive", action: () => this.extract(pane, entry, "folder") },
      !many && !ro && !remote && isArchive(entry) && { label: t("Estrai qui"), icon: "archive", action: () => this.extract(pane, entry, "here") },
      !many && !ro && !remote && isArchive(entry) && { label: t("Estrai in…"), icon: "archive", action: () => this.extract(pane, entry, "pick") },
      !many && dir && { label: t("Aggiungi ai preferiti"), icon: "star", action: () => this.toggleFavorite(entry.path) },
      "-",
      dir && { label: t("Calcola dimensione"), icon: "drive", action: () => this.computeSizes(pane, list) },
      !many && dir && !ro && !remote && { label: t("Analisi spazio"), icon: "pie", action: () => this.analyseSpace(entry.path) },
      !many && dir && !ro && !remote && { label: t("Trova duplicati…"), icon: "copy", action: () => findDuplicates(this, entry.path) },
      !many && pane.checksumable(entry) && { label: t("Checksum…"), icon: "shield", action: () => pane.checksumDialog(entry) },
      !remote && { label: t("Copia percorso"), icon: "link", key: "Ctrl+Shift+C", action: () => this.copyPaths(list, "nas") },
      !remote && { label: t("Copia percorso di rete (\\\\NAS)"), icon: "link", action: () => this.copyPaths(list, "smb") },
      remote && { label: t("Copia indirizzo"), icon: "link", key: "Ctrl+Shift+C", action: () => this.copyPaths(list, "smb") },
      (!remote || this.connOf(pane.path)?.kind === "smb") && { label: t("Copia indirizzo smb://"), icon: "link", action: () => this.copyPaths(list, "url") },
      !many && !ro && !remote && { label: t("Apri in File Station"), icon: "external", action: () => this.fileStation(dir ? entry.path : parentOf(entry.path)) },
      "-",
      !share && !bin && !ro && !fixed && { label: pane.recycle && !pane.path.includes("#recycle") ? t("Sposta nel Cestino") : t("Elimina"), icon: "trash", key: "Canc", danger: true, action: () => this.remove(pane) },
      !share && !bin && !ro && !fixed && pane.recycle && { label: t("Elimina definitivamente"), icon: "trash", key: "Shift+Canc", danger: true, action: () => this.remove(pane, true) },
      !many && entry.full !== undefined && !ro && !remote && { label: t("Svuota il Cestino"), icon: "trash", danger: true, action: () => this.emptyBin(entry.path) },
      "-",
      { label: t("Proprietà"), icon: "info", key: "Ctrl+I", action: () => (prefs.info ? this.infoRoom() : this.toggleInfo()) },
      !ro && !fixed && remote && this.connOf(pane.path)?.kind === "sftp" && { label: t("Permessi…"), icon: "shield", action: () => changeModes(list) },
      !many && shareObj && !shareObj.home && shareObj.volume && !this.removableShare(entry.path) && { label: t("Permessi…"), icon: "shield", action: () => sharePermissions(shareObj) },
      !many && share && this.removableShare(entry.path) && "-",
      !many && share && this.removableShare(entry.path) && { label: t("Espelli"), icon: "eject", action: () => this.eject(entry.name) },
    ]);
  },

  newMenu(pane, anchor) {
    const r = anchor.getBoundingClientRect();
    const disabled = pane.path === "/" || !!pane.archive;
    openMenu(r.left, r.bottom + 4, [
      { label: t("Nuova cartella"), icon: "folderPlus", key: "Ctrl+Shift+N", disabled, action: () => this.newFolder(pane) },
      { label: t("Carica file…"), icon: "upload", key: "Ctrl+U", disabled, action: () => this.pickUpload("files", pane) },
      { label: t("Carica cartella…"), icon: "upload", disabled, action: () => this.pickUpload("folder", pane) },
      "-",
      { label: t("Nuova scheda"), icon: "plus", key: "Ctrl+T", action: () => this.newTab(this.newTabPath()) },
    ]);
  },

  /** Why the two panes cannot be synchronized now, or null when they can. */
  syncProblem() {
    const other = this.other();
    if (!other) return t("Apri il doppio pannello (F3) con le due cartelle da sincronizzare");
    // of a server, a folder too: not the list of its shares
    const ok = (p) => p.path !== "/" && !p.archive && !(isRemote(p.path) && p.path.split("/").length < 3);
    if (!ok(this.pane) || !ok(other)) return t("Apri in ogni pannello una cartella da sincronizzare (non la radice né un archivio)");
    if (isRemote(this.pane.path) && isRemote(other.path)) return t("Si sincronizza con un server una cartella del NAS, non due server tra loro");
    const [a, b] = [this.pane.path, other.path];
    if (a === b) return t("I due pannelli mostrano la stessa cartella");
    if (a.startsWith(b + "/") || b.startsWith(a + "/")) return t("Una cartella sta dentro l'altra: scegline due separate");
    return null;
  },

  canSync() {
    return !this.syncProblem();
  },

  /** The synchronization dialog, or why it cannot open. */
  startSync() {
    const problem = this.syncProblem();
    if (problem) return toast(problem);
    syncFolders(this, ...this.current.panes);
  },

  moreMenu(pane, anchor) {
    const r = anchor.getBoundingClientRect();
    const fav = (prefs.favorites || []).some((f) => f.path === pane.path);
    const undoing = undoLabel();
    const redoing = redoLabel();
    // the buttons a narrow pane has no room for
    const away = [...pane.el.querySelectorAll(".toolbar button:not(.crumb, .crumb-more)")].filter((b) => !b.offsetWidth);
    openMenu(r.right - 240, r.bottom + 4, [
      ...away.map((b) => {
        const [, label, key] = b.title.match(/^(.*?)(?: \(([^()]*)\))?$/);
        return { label: (b.classList.contains("on") ? "✓ " : "") + label, key, disabled: b.disabled, action: () => b.click() };
      }),
      "-",
      { label: undoing ? t("Annulla: {s}", { s: undoing }) : t("Niente da annullare"), icon: "undo", key: "Ctrl+Z", disabled: !undoing, action: () => undo() },
      { label: redoing ? t("Ripeti: {s}", { s: redoing }) : t("Niente da ripetere"), icon: "redo", key: "Ctrl+Y", disabled: !redoing, action: () => redo() },
      "-",
      { label: t("Seleziona tutto"), key: "Ctrl+A", action: () => pane.selectAll() },
      { label: t("Inverti selezione"), key: "Ctrl+Shift+I", action: () => pane.invertSelection() },
      { label: t("Seleziona per modello…"), icon: "filter", key: "+", action: () => selectByPattern(pane, "add") },
      { label: t("Deseleziona per modello…"), key: "−", action: () => selectByPattern(pane, "remove") },
      this.isSplit() && { label: (this.current.lock ? "✓ " : "") + t("Blocca la navigazione dei pannelli"), icon: "lock", key: "Ctrl+Shift+L", action: () => this.toggleLock() },
      this.isSplit() && { label: t("Seleziona le differenze"), icon: "split", key: "Ctrl+Shift+D", action: () => selectDifferences(...this.current.panes) },
      { label: t("Sincronizza le cartelle…"), icon: "refresh", action: () => this.startSync() },
      this.clipboard && { label: t("Incolla"), icon: "paste", key: "Ctrl+V", action: () => this.paste(pane) },
      this.clipboard && { label: t("Incolla con verifica"), icon: "shield", key: "Ctrl+Shift+V", action: () => this.paste(pane, pane.path, true) },
      "-",
      { title: t("Ordina per") },
      ...[["name", "Nome"], ["size", "Dimensione"], ["mtime", "Modificato"], ["kind", "Tipo"]].map(([k, l]) => ({
        label: t(l) + (pane.sort.key === k ? (pane.sort.dir > 0 ? "  ▲" : "  ▼") : ""),
        action: () => pane.setSort(k),
      })),
      { label: (prefs.foldersFirst ? "✓ " : "") + t("Cartelle prima"), action: () => save({ foldersFirst: !prefs.foldersFirst }) },
      ...(pane.view === "list" && !pane.search && !pane.flat ? ["-", ...this.groupItems(pane)] : []),
      "-",
      { label: (prefs.sidebar ? "✓ " : "") + t("Barra laterale"), icon: "sidebar", key: "Ctrl+B", action: () => save({ sidebar: !prefs.sidebar }) },
      { label: t("Calcola dimensione delle cartelle"), icon: "drive", action: () => this.computeSizes(pane, pane.visible) },
      pane.path !== "/" && !pane.archive && !isRemote(pane.path) && { label: t("Ricerca avanzata…"), icon: "search", key: "Ctrl+Alt+F", action: () => advancedSearch(this, pane) },
      pane.path !== "/" && !pane.archive && !isRemote(pane.path) && { label: t("Trova duplicati…"), icon: "copy", action: () => findDuplicates(this, pane.path) },
      pane.path !== "/" && !pane.archive && !isRemote(pane.path) && { label: t("Analisi spazio"), icon: "pie", action: () => this.analyseSpace(pane.path) },
      pane.path !== "/" && { label: fav ? t("Togli dai preferiti") : t("Aggiungi ai preferiti"), icon: "star", key: "Ctrl+D", action: () => this.toggleFavorite(pane.path) },
      pane.path !== "/" && !isRemote(pane.path) && { label: t("Apri in File Station"), icon: "external", action: () => this.fileStation(pane.path) },
      "-",
      { label: t("Scorciatoie da tastiera"), icon: "keyboard", key: "?", action: () => openSettings("keys") },
      { label: t("Impostazioni"), icon: "settings", key: "Ctrl+,", action: () => openSettings() },
      { label: t("Informazioni su SynoFile"), icon: "info", action: () => openAbout() },
    ]);
  },

  /** "Group by" of the details view, for a menu. */
  groupItems(pane) {
    const by = pane.groupBy();
    return [
      { title: t("Raggruppa per") },
      { label: (!by ? "✓ " : "") + t("Nessun gruppo"), action: () => pane.setGroupBy("") },
      ...GROUPS.map((g) => ({ label: (by === g.key ? "✓ " : "") + t(g.label), action: () => pane.setGroupBy(g.key) })),
    ];
  },

  columnsMenu(x, y, pane) {
    const c = prefs.columns;
    const toggle = (k) => save({ columns: { ...c, [k]: !c[k] } });
    openMenu(x, y, [
      { title: t("Colonne") },
      { label: (c.mode ? "✓ " : "") + t("Permessi"), action: () => toggle("mode") },
      { label: (c.owner ? "✓ " : "") + t("Proprietario"), action: () => toggle("owner") },
      { label: (c.size ? "✓ " : "") + t("Dimensione"), action: () => toggle("size") },
      { label: (c.mtime ? "✓ " : "") + t("Modificato"), action: () => toggle("mtime") },
      { label: (c.kind ? "✓ " : "") + t("Tipo"), action: () => toggle("kind") },
      { label: (c.btime ? "✓ " : "") + t("Creato"), action: () => toggle("btime") },
      { label: (c.atime ? "✓ " : "") + t("Ultimo accesso"), action: () => toggle("atime") },
      { label: (c.res ? "✓ " : "") + t("Risoluzione"), action: () => toggle("res") },
      { label: (c.dur ? "✓ " : "") + t("Durata"), action: () => toggle("dur") },
      ...(pane && !pane.search && !pane.flat ? ["-", ...this.groupItems(pane)] : []),
    ]);
  },
};
