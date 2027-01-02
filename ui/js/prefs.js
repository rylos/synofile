// Preferences: kept on the NAS per DSM user (so they follow from one
// computer to another), with a local copy for a fast first paint.

import { api } from "./api.js";
import { setBinary } from "./format.js";
import { setFolderIcons } from "./icons.js";

export const DEFAULTS = {
  theme: "dark", // dark, light, system
  icons: true,
  colors: true, // eza colours on names and icons
  greySystem: true, // system folders (#recycle, #snapshot…) in grey
  llColumns: true, // eza colours on permissions, sizes and dates
  size: "normal", // small, normal, large
  density: "normal", // compact, normal
  foldersFirst: true,
  expandFolders: true,
  showHidden: false,
  binarySizes: true,
  relativeDates: false,
  fullDates: false,
  columns: { mode: true, owner: false, size: true, mtime: true, kind: false, btime: false, atime: false, res: false, dur: false },
  colWidths: {}, // column → the width given by dragging, in pixels
  singleClick: false,
  vimKeys: false,
  confirmDelete: true,
  sidebar: true,
  info: false,
  view: "list",
  sort: { key: "name", dir: 1 },
  conflict: "ask",
  limit: 0,
  openDialog: true,
  notify: true,
  closeAtEnd: true, // the transfer dialog closes itself when the job ends without errors
  favorites: [],
  folderIcons: { paths: {}, names: {} }, // icons given by hand: by path, or to every folder of a name
  tabs: null,
  perFolder: false, // view and sort remembered for each folder
  folderViews: {}, // path → { view, sort }
  folderPairs: {}, // navigation lock: folder → the one the other pane shows with it
  savedSearches: [], // the advanced search's saved ones: {name, o}
  renamePresets: [], // the batch rename's saved ways: {name, o}
  layouts: [], // the tabs saved under a name: {name, tabs, current}
  groups: {}, // path → how the details view groups it: kind, date, size, initial
  hiddenLast: false,
  todayHighlight: false,
  startIn: "last", // last, shares, folder
  newTabIn: "current", // current, shares, folder
  startFolder: "",
  dsmTray: true, // the icon in DSM's taskbar while transfers run
  showFavorites: true, // the Favourites section of the sidebar
  volumeNames: true, // the names given in Storage Manager, else "Volume 1"
  volumeOrder: [], // the sidebar's groups in the order chosen by dragging
  pack: { ext: ".zip", level: "normal" }, // the last archive made
  pickerLast: {}, // purpose (copy, move, extract) → the folder last chosen in the picker
  pickerRecent: [], // the folders last chosen in the picker, the newest first
};

const LOCAL = "synofile.prefs";
export const prefs = structuredClone(DEFAULTS);
const listeners = new Set();

/** fn(keys): the keys that changed, or null when everything may have. */
export function onChange(fn) {
  listeners.add(fn);
}

function merge(saved) {
  for (const [k, v] of Object.entries(saved || {})) {
    if (k in DEFAULTS) prefs[k] = v && typeof v === "object" && !Array.isArray(v) && DEFAULTS[k] ? { ...DEFAULTS[k], ...v } : v;
  }
}

export function loadLocal() {
  try {
    merge(JSON.parse(localStorage.getItem(LOCAL) || "{}"));
  } catch {}
  apply();
}

/**
 * The preferences kept on the NAS: `remote` when they came already (the
 * init route), else asked for. Listeners hear about it when they differ
 * from the local copy the page started with.
 */
export async function loadRemote(remote) {
  const before = JSON.stringify(prefs);
  try {
    if (remote === undefined) remote = await api.prefs();
    if (remote && Object.keys(remote).length) merge(remote);
  } catch {}
  apply();
  if (JSON.stringify(prefs) !== before) {
    try {
      localStorage.setItem(LOCAL, JSON.stringify(prefs));
    } catch {}
    listeners.forEach((fn) => fn(null));
  }
}

let timer = 0;
// a change not sent to the NAS yet
let pending = false;
/** Sends the preferences now; `leaving`: the page is going away, the request must outlive it. */
function push(leaving = false) {
  clearTimeout(timer);
  pending = false;
  // a keepalive body over the browser's limit is refused: sent the usual way then
  const keepalive = leaving && new TextEncoder().encode(JSON.stringify(prefs)).length < 60000;
  api.savePrefs(prefs, keepalive).catch(() => {});
}
// a reload or a closed tab right after a change: without this the NAS keeps the old value,
// and gives it back at the next start
addEventListener("pagehide", () => pending && push(true));
document.addEventListener("visibilitychange", () => document.hidden && pending && push(true));
/**
 * Changes and keeps preferences. Listeners hear only the keys whose value
 * really changed, so remembering the tabs after each folder opened does
 * not redraw the panes.
 */
export function save(patch) {
  const keys = [];
  for (const [k, v] of Object.entries(patch || {})) {
    // the same object back may have been changed in place: count it
    if ((v === prefs[k] && v && typeof v === "object") || JSON.stringify(prefs[k]) !== JSON.stringify(v)) keys.push(k);
    prefs[k] = v;
  }
  apply();
  try {
    localStorage.setItem(LOCAL, JSON.stringify(prefs));
  } catch {}
  clearTimeout(timer);
  pending = true;
  timer = setTimeout(push, 700);
  if (keys.length || !patch) listeners.forEach((fn) => fn(patch ? keys : null));
}

/** The look of the page follows the preferences at once. */
export function apply() {
  setFolderIcons(prefs.folderIcons);
  const root = document.documentElement;
  const theme = prefs.theme === "system" ? (matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark") : prefs.theme;
  root.dataset.theme = theme;
  root.dataset.size = prefs.size;
  root.dataset.density = prefs.density;
  const app = document.getElementById("app");
  if (app) {
    app.classList.toggle("no-icons", !prefs.icons);
    app.classList.toggle("no-colors", !prefs.colors);
    app.classList.toggle("grey-system", !!prefs.greySystem);
    app.classList.toggle("no-ll", !prefs.llColumns);
    app.classList.toggle("no-sidebar", !prefs.sidebar);
  }
  setBinary(prefs.binarySizes);
}

matchMedia("(prefers-color-scheme: light)").addEventListener?.("change", () => prefs.theme === "system" && apply());
