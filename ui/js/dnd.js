// Drag and drop: items of the page moved or copied onto folders, files
// from the computer uploaded. Methods of App (main.js).

import { t } from "./i18n.js";
import { baseName } from "./format.js";
import { archiveOf, readOnlyToast } from "./archive.js";
import { $, openMenu, errorToast } from "./ui.js";
import { upload, fromDataTransfer } from "./uploads.js";

const shareOf = (path) => path.split("/").filter(Boolean)[0] || "";
const parentOf = (path) => path.slice(0, path.lastIndexOf("/")) || "/";

// a drag held still on a folder opens it, to drop deeper: one at a time
const SPRING_MS = 700;
let spring = null;
function disarm() {
  if (!spring) return;
  clearTimeout(spring.timer);
  spring.blink?.forEach(clearTimeout);
  spring = null;
}

export const dndMethods = {
  /**
   * Makes `el` take drops: items of this page (move or copy) and files
   * from the computer (upload). `dest(ev)` gives the folder, `hot(ev)` the
   * element to light up; with `open(path)`, holding the drag on a folder a
   * moment opens it (`open(path, true)` only says whether it would).
   */
  makeDropTarget(el, dest, hot, open) {
    let lit = null;
    const light = (on, ev) => {
      lit?.classList.remove("drop");
      lit = on ? (hot ? hot(ev) : el) : null;
      lit?.classList.add("drop");
    };
    el.addEventListener("dragover", (ev) => {
      const types = ev.dataTransfer.types;
      if (types.includes("application/x-synofile-tab")) return;
      const internal = types.includes("application/x-synofile");
      const files = types.includes("Files");
      if (!internal && !files) return;
      const d = dest(ev);
      if (!d) return;
      ev.preventDefault();
      ev.stopPropagation();
      ev.dataTransfer.dropEffect = files ? "copy" : this.dropOp(ev, d) === "copy" ? "copy" : "move";
      // blinking before it opens: the highlight is the blink's
      if (spring?.blink && spring.el === (hot ? hot(ev) : el)) return;
      light(true, ev);
      if (open && lit && this.springable(d) && open(d, true)) this.arm(d, lit, open);
      else if (spring && el.contains(spring.el)) disarm();
    });
    el.addEventListener("dragleave", (ev) => {
      if (el.contains(ev.relatedTarget)) return;
      light(false);
      if (spring && el.contains(spring.el)) disarm();
    });
    el.addEventListener("drop", async (ev) => {
      light(false);
      disarm();
      const d = dest(ev);
      if (!d) return;
      ev.preventDefault();
      ev.stopPropagation();
      $("#drop-overlay").hidden = true;
      const raw = ev.dataTransfer.getData("application/x-synofile");
      if (raw) {
        const { paths } = JSON.parse(raw);
        const op = this.dropOp(ev, d, paths);
        if (op === "ask") return this.dropMenu(ev, paths, d);
        this.transfer(op, paths, d);
      } else if (ev.dataTransfer.types.includes("Files")) {
        if (archiveOf(d)) return readOnlyToast();
        let items;
        try {
          items = await fromDataTransfer(ev.dataTransfer);
        } catch (e) {
          // a file or a folder the browser could not read
          return errorToast(e);
        }
        upload(d, items, () => this.refreshFolders([d]));
      }
    });
  },

  /**
   * Whether a drag held on `path` may open it: not one of the items dragged nor
   * the folder they come from, not inside an archive or a recycle bin.
   */
  springable(path) {
    const dragged = this.dragPaths || [];
    if (dragged.includes(path) || dragged.some((p) => parentOf(p) === path)) return false;
    return !archiveOf(path) && !path.split("/").includes("#recycle");
  },

  /** Starts the wait on `path`, unless already waiting there; the highlight blinks twice, then `open`. */
  arm(path, el, open) {
    if (spring && spring.path === path && spring.el === el) return;
    disarm();
    const mine = { path, el };
    mine.timer = setTimeout(() => {
      mine.blink = [0, 75, 150, 225].map((ms, i) => setTimeout(() => el.classList.toggle("drop", i % 2 === 1), ms));
      mine.blink.push(setTimeout(() => {
        if (spring !== mine) return;
        spring = null;
        open(path);
      }, 300));
    }, SPRING_MS);
    spring = mine;
  },

  /** Like Windows: within one shared folder a drop moves, across shares it copies; Ctrl copies, Shift moves, Alt asks. Out of a snapshot it always copies. */
  dropOp(ev, dest, paths) {
    if (ev.dataTransfer?.types.includes("application/x-synofile-fixed")) return "copy";
    if (ev.altKey) return "ask";
    if (ev.ctrlKey) return "copy";
    if (ev.shiftKey) return "move";
    const from = paths ? shareOf(paths[0]) : null;
    return from && from !== shareOf(dest) ? "copy" : "move";
  },

  dropMenu(ev, paths, dest) {
    openMenu(ev.clientX, ev.clientY, [
      { title: baseName(dest) },
      { label: t("Copia qui"), icon: "copy", action: () => this.transfer("copy", paths, dest) },
      { label: t("Sposta qui"), icon: "move", action: () => this.transfer("move", paths, dest) },
      { label: t("Copia qui con verifica"), icon: "shield", action: () => this.transfer("copy", paths, dest, true) },
      { label: t("Sposta qui con verifica"), icon: "shield", action: () => this.transfer("move", paths, dest, true) },
      "-",
      { label: t("Annulla"), icon: "close" },
    ]);
  },

  bindGlobalDrop() {
    let depth = 0;
    const overlay = $("#drop-overlay");
    addEventListener("dragenter", (e) => {
      if (!e.dataTransfer.types.includes("Files")) return;
      depth++;
      if (this.pane.path !== "/") {
        $("#drop-target").textContent = this.pane.path;
        overlay.hidden = false;
      }
    });
    addEventListener("dragleave", (e) => {
      if (!e.dataTransfer.types.includes("Files")) return;
      depth = Math.max(0, depth - 1);
      if (!depth) overlay.hidden = true;
    });
    addEventListener("dragover", (e) => e.dataTransfer.types.includes("Files") && e.preventDefault());
    // the drag is over, wherever it ended
    addEventListener("dragend", () => {
      this.dragPaths = null;
      disarm();
    });
    addEventListener("drop", (e) => {
      disarm();
      depth = 0;
      overlay.hidden = true;
      // files that missed every target are not opened by the browser; anything else (text
      // dragged into a field) is left to its target
      if (e.dataTransfer?.types.includes("Files")) e.preventDefault();
    });
  },
};
