// Undo (Ctrl+Z) and redo (Ctrl+Shift+Z, Ctrl+Y): the last renames, new folders, moves and
// copies, newest first, 30 steps at most. What a deletion threw away is in DSM's Recycle Bin
// instead.
//
// A step's `run` does it and answers its opposite, which goes on the other list: undoing a
// move is a move back, which redo moves back again. Only what was really done is in the
// opposite. Anything new the user does empties the redo list.

import { api } from "./api.js";
import { prefs } from "./prefs.js";
import { t, tn, count } from "./i18n.js";
import { int, esc, baseName, parentOf, joinPath } from "./format.js";
import { toast, errorToast, confirmBox } from "./ui.js";
import * as transfers from "./transfers.js";
import { renameMany } from "./rename.js";

const MAX = 30;
const undos = [];
const redos = [];
// grows with every new operation: an undo still at work then leaves nothing to redo
let epoch = 0;
// one step at a time
let working = false;
let app = null;
// thrown by a step: the user said no (the step goes back on its list)
const DECLINED = Symbol("declined");
// thrown by a step: the reason is already on screen (transfers.start shows its own errors)
const SHOWN = Symbol("shown");
/** A refusal that keeps the step on its list, to be tried again later. */
const notYet = (message) => Object.assign(new Error(message), { keep: true });

export function initUndo(theApp) {
  app = theApp;
}

const top = (list) => (list.length ? list[list.length - 1].label : null);
/** The label of what Ctrl+Z would undo, or null. */
export const undoLabel = () => top(undos);
/** The label of what Ctrl+Y would do again, or null. */
export const redoLabel = () => top(redos);

function push(list, step) {
  list.push(step);
  if (list.length > MAX) list.shift();
  // a quick job may have ended already, before its step was kept
  for (const g of step.groups || []) {
    const ended = transfers.latest(g.job);
    if (ended && transfers.finished(ended)) recordMade(g, ended);
  }
}

/** Something new the user did. */
function record(step) {
  epoch++;
  redos.length = 0;
  push(undos, step);
}

/** A transfer job of a step; its id, or SHOWN thrown when it did not start. */
async function job(request) {
  const id = await transfers.start(request);
  if (id == null) throw SHOWN;
  return id;
}

/** Refuses, for now, while job `id` is still at work. */
function ended(id) {
  const running = transfers.latest(id);
  if (running && !transfers.finished(running)) throw notYet(t("il trasferimento è ancora in corso"));
}

// never over what is there, whatever the usual answer to a name taken: "overwrite" and
// "newer" ask here
const safeConflict = () => (prefs.conflict === "overwrite" || prefs.conflict === "newer" ? "ask" : prefs.conflict);

/** Of `names`, those `dir` holds. */
const takenIn = async (dir, names) => new Map((await api.exists(dir, names)).taken.map((x) => [x.name, x]));

const leftBehind = (names) => (names.length ? t("il nome è già preso, resta dov'è: {n}", { n: names.slice(0, 3).join(", ") + (names.length > 3 ? "…" : "") }) : null);

// ---- renames ----

/** `pairs`: [path, new name], renamed all at once: swaps and shifts of names come out right. */
function renameStep(pairs, label, shallowFirst) {
  return {
    label,
    run: async () => {
      const { done, errors } = await renameMany(pairs, { shallowFirst });
      app.renamedPaths(done);
      app.refreshFolders([...new Set(pairs.map(([p]) => parentOf(p)))]);
      return {
        opposite: done.length ? renameStep(renamedBack(done), label, !shallowFirst) : null,
        error: errors.length ? new Error(errors.slice(0, 3).join("; ")) : null,
      };
    },
  };
}

const renamedBack = (done) => done.map(([from, name]) => [joinPath(parentOf(from), name), baseName(from)]);

/** `pairs`: [old path, new name] of items just renamed, all in one step (`label`: its name in the menu). */
export function recordRename(pairs, label) {
  if (!pairs.length) return;
  // the other way round: a folder takes its name back before what is inside it
  record(renameStep(renamedBack(pairs), label || t("Rinomina «{a}» in «{b}»", { a: baseName(pairs[0][0]), b: pairs[0][1] }), true));
}

// ---- new folders ----

/** A folder just made: undone only while it is still empty. */
export function recordNewFolder(path) {
  record(removeFolderStep(path));
}

function removeFolderStep(path) {
  const label = t("Nuova cartella «{n}»", { n: baseName(path) });
  return {
    label,
    run: async () => {
      const { entries } = await api.list(path);
      // whatever was put in it since is never thrown away
      if (entries.length) throw new Error(t("la cartella «{n}» non è più vuota", { n: baseName(path) }));
      const id = await job({ op: "delete", sources: [path], permanent: true });
      return { opposite: makeFolderStep(path, label, id) };
    },
  };
}

function makeFolderStep(path, label, deletion) {
  return {
    label,
    run: async () => {
      ended(deletion);
      await api.mkdir(parentOf(path), baseName(path));
      app.refreshFolders([parentOf(path)]);
      return { opposite: removeFolderStep(path) };
    },
  };
}

// ---- moves and copies ----

/**
 * Where the items of `g` really are: the NAS gave other names to those the destination does
 * not take, and says whether each was free (only then is it undone).
 */
function followNames(g, job) {
  const landed = new Map();
  // two of one name, from two folders: which is which is not known
  for (const l of job.landed || []) landed.set(l.src, landed.has(l.src) ? null : l);
  g.items = g.items.flatMap(([from, now]) => {
    const l = landed.get(baseName(from));
    if (l === undefined || l?.to === baseName(now)) return [[from, now]];
    return l?.fresh ? [[from, joinPath(g.dest, l.to)]] : [];
  });
}

/** Keeps what the job of `g` left: name -> {ino, size, mtime, dir}, once it ended. */
function recordMade(g, job) {
  if (g.made) return;
  followNames(g, job);
  g.made = takenIn(g.dest, g.items.map(([, now]) => baseName(now))).catch(() => null);
}

/** Of what the job of `g` left, what is still exactly that: its items, and the record. */
async function stillThere(g) {
  const made = await (g.made || null);
  if (!made) throw new Error(t("non so che cosa ha lasciato il trasferimento: non si annulla"));
  const now = await takenIn(g.dest, g.items.map(([, p]) => baseName(p)));
  const same = (a, b) => a && b && a.ino === b.ino && a.dir === b.dir && (a.dir || (a.size === b.size && a.mtime === b.mtime));
  // a failed or skipped item was never there
  return { made, left: g.items.filter(([, p]) => same(made.get(baseName(p)), now.get(baseName(p)))) };
}

/** The names the items of a job take in its destination, when not their own. */
const into = (pairs) => (pairs.some(([a, b]) => baseName(a) !== baseName(b)) ? { into: pairs.map(([, b]) => baseName(b)) } : {});

/** `groups`: {job, dest, items: [[from, now]]}, one for each folder a job filled. */
function transferStep(op, label, groups) {
  return {
    label,
    groups,
    run: async () => {
      for (const g of groups) ended(g.job);
      const found = [];
      for (const g of groups) found.push({ g, ...(await stillThere(g)) });
      if (!found.some((f) => f.left.length)) throw new Error(t("in «{n}» non c'è più niente com'era: non si annulla", { n: baseName(groups[0].dest) || groups[0].dest }));
      return op === "move" ? moveBack(label, found.flatMap((f) => f.left)) : removeCopies(label, found[0]);
    },
  };
}

/** Moves each [from, now] back where it came from, one job per folder of origin. */
async function moveBack(label, items) {
  const byParent = new Map();
  for (const item of items) {
    const parent = parentOf(item[0]);
    if (!byParent.has(parent)) byParent.set(parent, []);
    byParent.get(parent).push(item);
  }
  const groups = [];
  const stay = [];
  let error = null;
  for (const [parent, list] of byParent) {
    try {
      // what appeared there since keeps its name, and the item stays where it is
      const taken = await takenIn(parent, list.map(([from]) => baseName(from)));
      const free = list.filter(([from]) => !taken.has(baseName(from)));
      stay.push(...taken.keys());
      if (!free.length) continue;
      const id = await job({ op: "move", sources: free.map(([, now]) => now), dest: parent, conflict: safeConflict(), ...into(free.map(([from, now]) => [now, from])) });
      groups.push({ job: id, dest: parent, items: free.map(([from, now]) => [now, from]) });
    } catch (err) {
      error = err;
      break;
    }
  }
  return { opposite: groups.length ? transferStep("move", label, groups) : null, error: error || (stay.length ? new Error(leftBehind(stay)) : null) };
}

/** The new items of a copy go to the recycle bin, after asking; without one, for good. */
async function removeCopies(label, { g, made, left }) {
  const copies = left.map(([, p]) => p);
  const recycle = !!(await api.list(g.dest)).recycle;
  const n = count(copies.length, "elemento", "elementi", int);
  const ok = await confirmBox({
    title: t("Annullare la copia?"),
    message: recycle
      ? tn(copies.length, "{n} copiato in «{d}» finirà nel Cestino di DSM.", "{n} copiati in «{d}» finiranno nel Cestino di DSM.", { n, d: esc(baseName(g.dest) || g.dest) })
      : `<b style="color:var(--crit)">${tn(copies.length, "{n} verrà eliminato per sempre: non si può recuperare.", "{n} verranno eliminati per sempre: non si possono recuperare.", { n })}</b><br>${t("Il Cestino di questa cartella condivisa è disattivato.")}`,
    items: copies.map((p) => esc(baseName(p))),
    ok: recycle ? t("Sposta nel Cestino") : t("Elimina"),
    danger: !recycle,
    icon: "trash",
  });
  if (!ok) throw DECLINED;
  // the NAS checks once more that each is still as recorded before it deletes
  const expect = copies.map((p) => {
    const m = made.get(baseName(p));
    return { src: m.dir ? null : { size: m.size, mtime: m.mtime } };
  });
  const id = await job({ op: "delete", sources: copies, permanent: !recycle, expect });
  return recycle ? { opposite: copyAgainStep(label, g.dest, left, id) } : { opposite: null, note: t("non si può ripetere") };
}

function copyAgainStep(label, dest, items, deletion) {
  return {
    label,
    run: async () => {
      ended(deletion);
      const taken = await takenIn(dest, items.map(([, now]) => baseName(now)));
      const free = items.filter(([, now]) => !taken.has(baseName(now)));
      const error = taken.size ? new Error(leftBehind([...taken.keys()])) : null;
      if (!free.length) throw error;
      const id = await job({ op: "copy", sources: free.map(([from]) => from), dest, conflict: safeConflict(), ...into(free) });
      return { opposite: transferStep("copy", label, [{ job: id, dest, items: free }]), error };
    },
  };
}

/** Whether another step to undo already counts `name` in `dest` as made by its job. */
const claimed = (dest, name) => undos.some((s) => s.groups?.some((g) => g.dest === dest && g.items.some(([, now]) => baseName(now) === name)));

/**
 * A move or a copy just started as job `id`. `fresh`: the names the
 * destination did not hold before. Only those are undone, and only while
 * each is still the very item the job left there (its inode, size and date
 * recorded when the job ended: `jobFinished`): an item that was already
 * there, replaced or kept, or put there since by someone else, is never
 * moved back or thrown away. Two transfers into one folder never both
 * claim a name.
 */
export function recordTransfer(id, op, sources, dest, fresh) {
  if (id == null || !fresh) return;
  const items = sources.filter((p) => fresh.has(baseName(p)) && !claimed(dest, baseName(p))).map((p) => [p, joinPath(dest, baseName(p))]);
  if (!items.length) return;
  const n = count(items.length, "elemento", "elementi", int);
  const d = baseName(dest) || dest;
  record(transferStep(op, op === "move" ? t("Sposta {n} in «{d}»", { n, d }) : t("Copia {n} in «{d}»", { n, d }), [{ job: id, dest, items }]));
}

/** A transfer job ended (main.js refreshAfter): its step records what it left, once. */
export function jobFinished(job) {
  for (const g of [...undos, ...redos].flatMap((s) => s.groups || [])) {
    if (transfers.latest(g.job)?.id !== job.id) continue;
    // run again: what it left is more than the first time
    if (g.job !== job.id) Object.assign(g, { job: job.id, made: null });
    recordMade(g, job);
  }
}

// ---- the two lists ----

async function take(from, to, nothing, said) {
  if (working) return;
  const step = from.pop();
  if (!step) return toast(nothing());
  working = true;
  const began = epoch;
  try {
    const { opposite, error, note } = await step.run();
    if (opposite && (to === undos || began === epoch)) push(to, opposite);
    if (error) {
      if (error !== SHOWN) errorToast(error);
    } else toast(said(step.label) + (note ? ` · ${note}` : ""));
  } catch (err) {
    // the user said no, or the job is still running: it can be tried again
    if (err === DECLINED || err?.keep) from.push(step);
    if (err !== DECLINED && err !== SHOWN) errorToast(err);
  } finally {
    working = false;
  }
}

/** Undoes the last step. */
export const undo = () => take(undos, redos, () => t("Niente da annullare"), (s) => t("Annullato: {s}", { s }));
/** Does again the last step undone. */
export const redo = () => take(redos, undos, () => t("Niente da ripetere"), (s) => t("Ripetuto: {s}", { s }));
