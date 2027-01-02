//! Two folder trees side by side, for synchronizing them: what is only on
//! one side (a folder there is reported whole, not walked), and the files
//! on both sides that differ, by size or by date (two seconds of slack, as
//! FAT and SMB keep). The answer streams JSON lines like the checksum's.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::json;

use crate::cgi::{self, ApiError};

const MAX: usize = 20000;

#[derive(Serialize, Debug, PartialEq)]
pub struct Diff {
    /// relative to the left root
    pub path: String,
    /// relative to the right root, where the names are others there
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_b: Option<String>,
    /// a: only on the left, b: only on the right, newer_a / newer_b: on both,
    /// one newer; size: on both, same date, another size; kind: a file on
    /// one side, a folder on the other; unreadable: a side could not be read
    /// there, so nothing about it can be decided (never a deletion)
    pub what: &'static str,
    pub dir: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub a: Option<Side>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub b: Option<Side>,
}

#[derive(Serialize, Debug, PartialEq, Clone, Copy)]
pub struct Side {
    pub size: u64,
    pub mtime: i64,
}

struct Node {
    /// its own name: the key is the one both sides are compared by
    name: String,
    dir: bool,
    side: Side,
    /// its details could not be read
    unreadable: bool,
}

/// The items of a folder; None when the folder cannot be read. Names that
/// are not UTF-8 are left out (counted in `skipped`): a path rebuilt from
/// a lossy name would point at nothing, or at something else. `fit`: known by
/// the names the other side takes.
fn children(dir: &Path, fit: bool, skipped: &mut u64) -> Option<BTreeMap<String, Node>> {
    let mut out = BTreeMap::new();
    let rd = fs::read_dir(dir).ok()?;
    for item in rd {
        let Ok(item) = item else { return None };
        let Ok(name) = item.file_name().into_string() else {
            *skipped += 1;
            continue;
        };
        if crate::fsops::is_system_name(&name) || name == crate::shares::RECYCLE || name == "#snapshot" {
            continue;
        }
        // a symbolic link is compared as itself, never followed
        let node = match fs::symlink_metadata(item.path()) {
            Ok(meta) => Node { name: name.clone(), dir: meta.is_dir(), side: Side { size: if meta.is_dir() { 0 } else { meta.len() }, mtime: meta.mtime() }, unreadable: false },
            Err(_) => Node { name: name.clone(), dir: false, side: Side { size: 0, mtime: 0 }, unreadable: true },
        };
        out.insert(name, node);
    }
    if fit {
        for (own, name) in crate::destname::fit_all(out.keys().cloned().collect::<Vec<_>>().iter().map(String::as_str)) {
            if let Some(node) = out.remove(&own) {
                out.insert(name, node);
            }
        }
    }
    Some(out)
}

/// The same date, give or take: two seconds (FAT, SMB), or one hour and two
/// seconds (FAT and exFAT keep local time, and summer time moves it).
fn same_time(a: i64, b: i64) -> bool {
    let d = (a - b).abs();
    d <= 2 || (3598..=3602).contains(&d)
}

pub fn send(out: &mut impl Write, a: &Path, b: &Path) -> Result<(), ApiError> {
    if !fs::metadata(a)?.is_dir() || !fs::metadata(b)?.is_dir() {
        return Err(ApiError::bad_request(t!("si confrontano due cartelle", "two folders are compared")));
    }
    cgi::head(out, 200, &[("Content-Type", "application/x-ndjson"), ("X-Accel-Buffering", "no")])?;
    out.flush()?;
    let mut at = Instant::now();
    let mut tick = |n: u64| -> io::Result<()> {
        if at.elapsed() < Duration::from_millis(500) {
            return Ok(());
        }
        at = Instant::now();
        writeln!(out, "{}", json!({ "folders": n }))?;
        out.flush()
    };
    let result = compare(a, b, &mut tick);
    let line = match result {
        Ok((diffs, folders, more, skipped)) => json!({ "diffs": diffs, "folders": folders, "more": more, "skipped": skipped }),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
        Err(e) => json!({ "error": crate::fsops::describe(&e) }),
    };
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
    Ok(())
}

type Outcome = (Vec<Diff>, u64, bool, u64);

pub fn compare(a: &Path, b: &Path, tick: &mut impl FnMut(u64) -> io::Result<()>) -> io::Result<Outcome> {
    let adapts = |from: &Path, to: &Path| crate::destname::refuses(to, &[]) && !crate::destname::same_place(from, to);
    compare_fitted(a, b, (adapts(a, b), adapts(b, a)), tick)
}

/// `fit`: whether the names of the left and of the right are compared as the other side takes
/// them. Without it a mirror would remove the copy it has just made under another name.
fn compare_fitted(a: &Path, b: &Path, fit: (bool, bool), tick: &mut impl FnMut(u64) -> io::Result<()>) -> io::Result<Outcome> {
    let mut diffs = Vec::new();
    let mut folders = 0u64;
    let mut skipped = 0u64;
    let mut stack = vec![(PathBuf::new(), PathBuf::new())];
    while let Some((rel, rel_b)) = stack.pop() {
        folders += 1;
        tick(folders)?;
        let (Some(left), Some(right)) = (children(&a.join(&rel), fit.0, &mut skipped), children(&b.join(&rel_b), fit.1, &mut skipped)) else {
            // one side cannot be read here: what it lacks is unknown, not missing
            if diffs.len() >= MAX {
                return Ok((diffs, folders, true, skipped));
            }
            let (path, path_b) = both(&rel, &rel_b);
            diffs.push(Diff { path, path_b, what: "unreadable", dir: true, a: None, b: None });
            continue;
        };
        let names: std::collections::BTreeSet<&String> = left.keys().chain(right.keys()).collect();
        for name in names {
            let (l, r) = (left.get(name), right.get(name));
            // what is on one side only would get, on the other, the name they are compared by
            let (here, there) = (rel.join(l.map_or(name, |l| &l.name)), rel_b.join(r.map_or(name, |r| &r.name)));
            let (path, path_b) = both(&here, &there);
            let diff = match (l, r) {
                (Some(l), r) if l.unreadable || r.is_some_and(|r| r.unreadable) => Some(Diff { path, path_b, what: "unreadable", dir: false, a: None, b: None }),
                (None, Some(r)) if r.unreadable => Some(Diff { path, path_b, what: "unreadable", dir: false, a: None, b: None }),
                (Some(l), None) => Some(Diff { path, path_b, what: "a", dir: l.dir, a: Some(l.side), b: None }),
                (None, Some(r)) => Some(Diff { path, path_b, what: "b", dir: r.dir, a: None, b: Some(r.side) }),
                (Some(l), Some(r)) if l.dir != r.dir => Some(Diff { path, path_b, what: "kind", dir: l.dir, a: Some(l.side), b: Some(r.side) }),
                (Some(l), Some(_)) if l.dir => {
                    stack.push((here, there));
                    None
                }
                (Some(l), Some(r)) => {
                    let what = if same_time(l.side.mtime, r.side.mtime) {
                        (l.side.size != r.side.size).then_some("size")
                    } else if l.side.mtime > r.side.mtime {
                        Some("newer_a")
                    } else {
                        Some("newer_b")
                    };
                    what.map(|what| Diff { path, path_b, what, dir: false, a: Some(l.side), b: Some(r.side) })
                }
                (None, None) => None,
            };
            if let Some(d) = diff {
                if diffs.len() >= MAX {
                    return Ok((diffs, folders, true, skipped));
                }
                diffs.push(d);
            }
        }
    }
    diffs.sort_by(|x, y| x.path.cmp(&y.path));
    Ok((diffs, folders, false, skipped))
}

/// The paths of an item on the two sides, the second only when it is another.
fn both(a: &Path, b: &Path) -> (String, Option<String>) {
    (a.to_string_lossy().into_owned(), (a != b).then(|| b.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mirror_knows_its_copy_under_another_name() {
        let base = std::env::temp_dir().join(format!("synofile-cmpfit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (a, b) = (base.join("a"), base.join("b"));
        for (root, names) in [(&a, ["s: 1/e?1", "s: 1/e*1", "x:y"]), (&b, ["s_ 1/e_1 (2)", "s_ 1/e_1", "x_y"])] {
            for n in names {
                let p = root.join(n);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, "1").unwrap();
                fs::File::options().write(true).open(&p).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000)).unwrap();
            }
        }
        fs::write(b.join("s_ 1/only"), "1").unwrap();
        fs::write(a.join("s: 1/new?"), "1").unwrap();
        let fitted = |a: &Path, b: &Path, fit| compare_fitted(a, b, fit, &mut |_| Ok(())).unwrap().0;
        let got = fitted(&a, &b, (true, false));
        let seen: Vec<_> = got.iter().map(|d| (d.path.as_str(), d.path_b.as_deref().unwrap(), d.what)).collect();
        assert_eq!(seen, [("s: 1/new?", "s_ 1/new_", "a"), ("s: 1/only", "s_ 1/only", "b")]);
        // the other way round
        assert_eq!(fitted(&b, &a, (false, true)).len(), 2);
        assert!(fitted(&a, &b, (false, false)).len() > 2);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn compares_two_trees() {
        let base = std::env::temp_dir().join(format!("synofile-cmp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (a, b) = (base.join("a"), base.join("b"));
        for d in [&a, &b] {
            fs::create_dir_all(d.join("both")).unwrap();
            fs::write(d.join("same.txt"), "x").unwrap();
        }
        fs::create_dir_all(a.join("onlya/deep")).unwrap();
        fs::write(a.join("both/new.txt"), "new").unwrap();
        fs::write(b.join("both/new.txt"), "old").unwrap();
        fs::write(b.join("onlyb.txt"), "b").unwrap();
        fs::write(a.join("kind"), "f").unwrap();
        fs::create_dir_all(b.join("kind")).unwrap();
        // the same date on both sides of same.txt; new.txt newer on the left
        let set = |p: &Path, t: i64| {
            let f = fs::File::options().write(true).open(p).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(t as u64)).unwrap();
        };
        set(&a.join("same.txt"), 1_000_000);
        set(&b.join("same.txt"), 1_000_001);
        set(&a.join("both/new.txt"), 2_000_000);
        set(&b.join("both/new.txt"), 1_000_000);
        let (diffs, _, more, _) = compare(&a, &b, &mut |_| Ok(())).unwrap();
        assert!(!more);
        let got: Vec<(&str, &str)> = diffs.iter().map(|d| (d.path.as_str(), d.what)).collect();
        assert_eq!(got, vec![("both/new.txt", "newer_a"), ("kind", "kind"), ("onlya", "a"), ("onlyb.txt", "b")]);
        // a folder of the right that cannot be read: unknown, never "only on the left"
        use std::os::unix::fs::PermissionsExt;
        fs::write(a.join("both/x.txt"), "x").unwrap();
        fs::set_permissions(b.join("both"), fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(b.join("both")).is_ok(); // root reads anyway
        let (diffs, _, _, _) = compare(&a, &b, &mut |_| Ok(())).unwrap();
        fs::set_permissions(b.join("both"), fs::Permissions::from_mode(0o755)).unwrap();
        if !readable {
            assert!(diffs.iter().any(|d| d.path == "both" && d.what == "unreadable"));
            assert!(!diffs.iter().any(|d| d.path.starts_with("both/")));
        }
        let _ = fs::remove_dir_all(&base);
    }
}
