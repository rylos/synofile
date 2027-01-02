// Names a destination does not take, for the uploads: the rule of
// src/destname.rs (FAT, exFAT, NTFS and Windows shares).

const REFUSED = /[\\:*?"<>|\u0000-\u001f]/g;
const LONGEST = 255;
const bytes = (s) => new TextEncoder().encode(s).length;

/** The name such a place takes for `name`. */
export function fit(name) {
  const s = name.replace(/ +$/, "").replace(REFUSED, "_").replace(/\.$/, "_");
  return s || "_";
}

function splitExt(name) {
  const i = /.\.tar\.(gz|bz2|xz|zst|lz4|lzma)$/i.test(name) ? name.toLowerCase().lastIndexOf(".tar.") : name.lastIndexOf(".");
  return i > 0 ? [name.slice(0, i), name.slice(i)] : [name, ""];
}

/** The names of one folder that change, each with its new one: never two alike. */
export function fitAll(names) {
  const out = new Map();
  const changed = names.filter((n) => fit(n) !== n).sort();
  const taken = new Set(names.filter((n) => fit(n) === n).map((n) => n.toLowerCase()));
  for (const n of changed) {
    const first = fit(n);
    const [stem, ext] = splitExt(first);
    let to = first;
    for (let i = 2; taken.has(to.toLowerCase()); i++) {
      const tail = ` (${i})${ext}`;
      const cut = [...stem];
      while (cut.length && bytes(cut.join("") + tail) > LONGEST) cut.pop();
      to = cut.join("") + tail;
    }
    taken.add(to.toLowerCase());
    out.set(n, to);
  }
  return out;
}

/** The items of an upload under names the destination takes, and how many names changed. */
export function fitItems(items) {
  const folders = new Map(); // folder -> the names in it
  for (const { rel } of items) {
    const parts = rel.split("/");
    parts.forEach((n, i) => {
      const dir = parts.slice(0, i).join("/");
      if (!folders.has(dir)) folders.set(dir, new Set());
      folders.get(dir).add(n);
    });
  }
  const fitted = new Map([...folders].map(([dir, names]) => [dir, fitAll([...names])]));
  const adapted = [...fitted.values()].reduce((n, m) => n + m.size, 0);
  if (!adapted) return { items, adapted };
  const path = (rel) => {
    const parts = rel.split("/");
    return parts.map((n, i) => fitted.get(parts.slice(0, i).join("/")).get(n) ?? n).join("/");
  };
  return { items: items.map((it) => ({ ...it, rel: path(it.rel) })), adapted };
}
