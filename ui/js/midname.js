// Names that do not fit, cut in the middle: the end and the extension still show, where
// names mostly differ. The rule is ryfile's.
import { highlight } from "./fuzzy.js";
import { esc } from "./format.js";

/** The length of a name's extension with its dot, ".tar.gz" counted whole; 0 for none. */
function extLength(name) {
  const two = name.match(/^.+(\.tar\.(gz|bz2|xz|zst|lz4|lzma))$/i);
  if (two) return two[1].length;
  const dot = name.lastIndexOf(".");
  return dot > 0 ? [...name.slice(dot)].length : 0;
}

/**
 * How many characters of the start and of the end to keep out of `keep`: half is the end,
 * more when the extension needs it, never past two thirds.
 */
export function shares(keep, ext) {
  const end = Math.max(Math.floor(keep / 2), Math.min(ext + 2, Math.floor((keep * 2) / 3)));
  return [keep - end, end];
}

let pen;
const widths = new Map(); // font → character → width

function charWidth(font, ch) {
  let of = widths.get(font);
  if (!of) widths.set(font, (of = new Map()));
  let w = of.get(ch);
  if (w === undefined) {
    pen ??= document.createElement("canvas").getContext("2d");
    pen.font = font;
    of.set(ch, (w = pen.measureText(ch).width));
  }
  return w;
}

/** The markup of `name` with `keep` characters, those at `positions` marked. */
function cutHTML(chars, keep, ext, positions) {
  const [a, b] = shares(keep, ext);
  const head = chars.slice(0, a).join("");
  const tail = chars.slice(chars.length - b).join("");
  const from = chars.join("").length - tail.length;
  const at = positions || [];
  return highlight(head, at.filter((p) => p < head.length), esc) + "…" + highlight(tail, at.filter((p) => p >= from).map((p) => p - from), esc);
}

/**
 * Cuts the names in `els` that overflow their element. `info(el)`: {name, dir, positions}.
 * Reads first, then writes: one layout for a screen of rows, a few for tiles of two lines.
 */
export function cutNames(els, info) {
  const over = [];
  for (const el of els) {
    const lines = el.scrollHeight > el.clientHeight + 2 && el.classList.contains("tname");
    if (!el.clientWidth || !(lines || el.scrollWidth > el.clientWidth)) continue;
    const it = info(el);
    if (!it) continue;
    const chars = [...it.name];
    const css = lines ? {} : getComputedStyle(el);
    over.push({ el, it, chars, lines, ext: it.dir ? 0 : extLength(it.name), room: el.clientWidth, font: css.font, bold: `800 ${css.fontSize} ${css.fontFamily}` });
  }
  const show = (o, keep) => (o.el.innerHTML = cutHTML(o.chars, keep, o.ext, o.it.positions));
  for (const o of over.filter((o) => !o.lines)) {
    // what the filter found is bolder; positions count as the string does
    const hit = new Set(o.it.positions || []);
    let at = 0;
    const w = o.chars.map((c) => {
      const font = hit.has(at) ? o.bold : o.font;
      at += c.length;
      return charWidth(font, c);
    });
    const sum = (a, b) => w.slice(a, b).reduce((x, y) => x + y, 0);
    const fits = (keep) => {
      const [a, b] = shares(keep, o.ext);
      return sum(0, a) + charWidth(o.font, "…") + sum(w.length - b, w.length) <= o.room - 1;
    };
    let lo = Math.min(2, w.length);
    let hi = w.length - 1;
    while (lo < hi) {
      const mid = Math.ceil((lo + hi) / 2);
      if (fits(mid)) lo = mid;
      else hi = mid - 1;
    }
    show(o, lo);
  }
  // where the lines break only the page knows: all the tiles halve together
  let open = over.filter((o) => o.lines).map((o) => ({ ...o, lo: 2, hi: o.chars.length - 1 }));
  while (open.length) {
    for (const o of open) show(o, (o.mid = Math.ceil((o.lo + o.hi) / 2)));
    for (const o of open) o.fits = o.el.scrollHeight <= o.el.clientHeight + 2;
    for (const o of open) {
      if (o.fits) o.lo = o.mid;
      else o.hi = o.mid - 1;
      if (o.lo >= o.hi && o.mid !== o.lo) show(o, o.lo);
    }
    open = open.filter((o) => o.lo < o.hi);
  }
  for (const o of over) if (!o.el.closest("[title]")) o.el.title = o.it.name;
}
