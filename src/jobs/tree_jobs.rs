//! Two folders side by side, each on the NAS or on a server: the comparison
//! that reads the contents (or a server's folders), the synchronization with a
//! server, and the dates alone put right.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::remote_jobs::{End, Ends, Meta};
use super::{CHUNK, Cancelled, Engine, Event, FileState, Seen, Step, emit};
use crate::compare::{self, Diff, Found, Tree};
use crate::fsops::describe;
use crate::jobs::protocol::Expect;

/// A folder of a server, as the comparison reads it.
struct Server<'a> {
    end: &'a End,
    root: &'a Path,
}

impl Tree for Server<'_> {
    fn children(&self, rel: &Path, _skipped: &mut u64) -> io::Result<Option<Vec<Found>>> {
        let dir = self.root.join(rel);
        match self.end.list(&dir) {
            Ok(items) => Ok(Some(
                items
                    .into_iter()
                    .map(|(name, m)| Found {
                        name,
                        dir: m.dir,
                        side: compare::Side { size: if m.dir { 0 } else { m.size }, mtime: m.mtime },
                        // a link to a folder is never gone into: it may lead back above itself
                        unreadable: m.dir && m.link,
                    })
                    .collect(),
            )),
            // out of reach: the rest of its tree would look missing
            Err(e) if self.end.gone(&dir, &e) => Err(e),
            Err(_) => Ok(None),
        }
    }
}

/// What two files of the same size are to each other.
enum Same {
    Yes,
    No,
    /// one of the two changed while they were read
    Changed,
}

/// Fills as much of `buf` as the file still has.
fn fill(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// A file as it is now: nothing of it may change while it is read.
fn stamp(end: &End, path: &Path) -> io::Result<(u64, i64, i64, u64)> {
    if end.is_remote() {
        let (seen, part) = end.seen(path)?.unwrap_or((Seen { size: 0, mtime: 0 }, 0));
        return Ok((seen.size, seen.mtime, part, 0));
    }
    let m = fs::symlink_metadata(path)?;
    Ok((m.len(), m.mtime(), m.mtime_nsec(), m.ino()))
}

fn plain(p: &Path) -> bool {
    !p.as_os_str().is_empty() && p.components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

impl Engine {
    fn two_sides(&mut self) -> Option<(Ends, PathBuf, PathBuf)> {
        let (Some(b), [a]) = (self.spec.dest.clone(), self.spec.sources.as_slice()) else {
            self.fatal = Some(t!("sincronizzazione non valida", "invalid synchronization"));
            return None;
        };
        let a = a.clone();
        let (src, dst) = (self.connect(&a)?, self.connect(&b)?);
        for (end, path) in [(&src, &a), (&dst, &b)] {
            match end.stat(path) {
                Ok(m) if m.dir => {}
                Ok(_) => {
                    self.fatal = Some(t!("si confrontano due cartelle", "two folders are compared"));
                    return None;
                }
                Err(e) => {
                    self.fatal = Some(format!("{}: {}", self.display(path), describe(&e)));
                    return None;
                }
            }
        }
        Some((Ends::new(src, dst), a, b))
    }

    /// Compares `sources[0]` with `dest` and tells the differences (`Event::Compared`).
    /// With `contents` every pair of files of one size is read, whatever their dates.
    pub(super) fn compare(&mut self) -> Step<()> {
        let Some((ends, a, b)) = self.two_sides() else { return Ok(()) };
        self.p.phase = "scan".into();
        self.p.scanning = true;
        let adapts = |from: &Path, to: &Path| crate::destname::refuses(to, &self.spec.remotes) && !crate::destname::same_place(from, to);
        let fit = (adapts(&a, &b), adapts(&b, &a));
        let (left, right) = (tree(&ends.src, &a), tree(&ends.dst, &b));
        let contents = self.spec.contents;
        let result = compare::compare_trees(&*left, &*right, fit, contents, &mut |folders| {
            self.p.dirs = folders;
            self.checkpoint().map_err(|_| io::Error::from(io::ErrorKind::Interrupted))
        });
        self.p.scanning = false;
        let mut found = match result {
            Ok(found) => found,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(Cancelled),
            Err(e) => return Err(self.lost(&e)),
        };
        if contents {
            self.p.phase = "compare".into();
            (self.p.files_total, self.p.bytes_total) = found.same;
            for mut d in std::mem::take(&mut found.pairs) {
                self.checkpoint()?;
                let pa = a.join(&d.path);
                let pb = b.join(d.path_b.as_deref().unwrap_or(&d.path));
                let size = d.a.map_or(0, |s| s.size);
                self.p.current = d.path.clone();
                self.p.current_size = size;
                self.p.current_done = 0;
                let before = self.p.bytes_done;
                let what = match self.same(&ends, (&pa, &pb), &d) {
                    Ok(Same::Yes) if d.what.is_empty() => "",
                    Ok(Same::Yes) => "date",
                    Ok(Same::No) if d.what.is_empty() => "content",
                    Ok(Same::No) => d.what,
                    Ok(Same::Changed) => {
                        self.error_msg(&pa, t!("cambiato durante il confronto", "changed during the comparison"));
                        "changed"
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(Cancelled),
                    Err(e) if ends.src.gone(&pa, &e) || ends.dst.gone(&pb, &e) => return Err(self.lost(&e)),
                    Err(e) => {
                        self.error(&pa, &e);
                        "unreadable"
                    }
                };
                self.p.files_done += 1;
                // settled before its end: the rest is done without reading it
                self.free(size.saturating_sub(self.p.bytes_done - before));
                if what.is_empty() {
                    continue;
                }
                if found.full() {
                    break;
                }
                d.what = what;
                found.diffs.push(d);
            }
            self.p.current.clear();
            (self.p.current_size, self.p.current_done) = (0, 0);
            found.sort();
        }
        emit(&Event::Compared { found: found.json() });
        Ok(())
    }

    /// Whether two files that had one size have the same contents. Each is looked at again
    /// after it was read: one that changed meanwhile is never called the same.
    fn same(&mut self, ends: &Ends, (a, b): (&Path, &Path), d: &Diff) -> io::Result<Same> {
        let (ma, mb) = (ends.src.stat(a)?, ends.dst.stat(b)?);
        let as_listed = |m: &Meta, s: Option<compare::Side>| s.is_some_and(|s| s.mtime == m.mtime);
        if !as_listed(&ma, d.a) || !as_listed(&mb, d.b) {
            return Ok(Same::Changed);
        }
        if !ends.src.is_remote() && !ends.dst.is_remote() {
            let (la, lb) = (fs::symlink_metadata(a)?, fs::symlink_metadata(b)?);
            // one file reached by two ways
            if (la.dev(), la.ino()) == (lb.dev(), lb.ino()) {
                return Ok(Same::Yes);
            }
            // links: what they say, never what they lead to
            if la.is_symlink() && lb.is_symlink() {
                return Ok(if fs::read_link(a)? == fs::read_link(b)? { Same::Yes } else { Same::No });
            }
        }
        if ma.file != mb.file {
            return Ok(Same::No);
        }
        if !ma.file {
            // a pipe would be waited for without end
            return Err(io::Error::other(t!("collegamento o file speciale: non confrontato", "link or special file: not compared")));
        }
        let before = (stamp(&ends.src, a)?, stamp(&ends.dst, b)?);
        let size = d.a.map_or(0, |s| s.size);
        if before.0.0 != size || before.1.0 != size {
            return Ok(Same::Changed);
        }
        let (mut ra, mut rb) = (ends.src.reader(a)?, ends.dst.reader(b)?);
        let (mut xa, mut xb) = (vec![0u8; CHUNK / 4], vec![0u8; CHUNK / 4]);
        let same = loop {
            let (na, nb) = (fill(&mut *ra, &mut xa)?, fill(&mut *rb, &mut xb)?);
            self.advance(na as u64);
            if xa[..na] != xb[..nb] {
                break false;
            }
            if na == 0 {
                break true;
            }
            self.checkpoint().map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
        };
        drop((ra, rb));
        if (stamp(&ends.src, a)?, stamp(&ends.dst, b)?) != before {
            return Ok(Same::Changed);
        }
        Ok(if same { Same::Yes } else { Same::No })
    }

    /// The items of a synchronization: path on the left, path on the right, both sides as compared.
    fn sync_items(&self) -> Vec<(PathBuf, PathBuf, Option<Expect>)> {
        let into = if self.spec.into.len() == self.spec.members.len() { &self.spec.into } else { &self.spec.members };
        let items = self.spec.members.iter().zip(into).enumerate();
        // plain relative paths only: nothing may lead out of either folder
        items.map(|(i, (m, to))| (PathBuf::from(m), PathBuf::from(to), self.spec.expect.get(i).copied())).filter(|(m, to, _)| plain(m) && plain(to)).collect()
    }

    /// Whether both sides of an item are still as the comparison saw them.
    fn as_compared(&mut self, ends: &Ends, src: &Path, target: &Path, expect: Option<Expect>) -> Step<Option<(Meta, Option<Meta>)>> {
        self.checkpoint()?;
        if self.away(src, target) {
            return Ok(None);
        }
        let now = match ends.src.stat(src) {
            Ok(m) => m,
            Err(e) if ends.src.gone(src, &e) => return Err(self.lost(&e)),
            Err(_) => return Ok(self.changed_since(src)),
        };
        // a server's listing may be late: the file about to be replaced is asked itself
        let looked = ends.dst.stat(target).and_then(|m| {
            let seen = if m.file { ends.dst.seen(target)? } else { None };
            Ok(seen.map_or(m, |(s, _)| Meta { size: s.size, mtime: s.mtime, ..m }))
        });
        let old = match looked {
            Ok(m) => Some(m),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) if ends.dst.gone(target, &e) => return Err(self.lost(&e)),
            // not known to be missing: nothing is written over it
            Err(e) => {
                self.error(target, &e);
                return Ok(None);
            }
        };
        let seen = |m: &Meta| Seen { size: if m.dir { 0 } else { m.size }, mtime: m.mtime };
        if let Some(e) = expect {
            let src_same = now.dir || e.src.is_none_or(|s| s == seen(&now));
            let dst_same = match (&e.dst, &old) {
                (None, Some(_)) => false,
                (Some(d), Some(m)) => m.dir || *d == seen(m),
                _ => true,
            };
            if !src_same || !dst_same {
                return Ok(self.changed_since(src));
            }
        }
        Ok(Some((now, old)))
    }

    fn changed_since<T>(&mut self, src: &Path) -> Option<T> {
        self.error_msg(src, t!("cambiato dopo il confronto: saltato", "changed after the comparison: skipped"));
        None
    }

    /// A synchronization with a server on one side. What a server's file is replaced by leaves
    /// nothing behind (no recycle bin there); on the NAS the bin takes the old file first.
    pub(super) fn r_sync(&mut self) -> Step<()> {
        let Some((ends, root, dest)) = self.two_sides() else { return Ok(()) };
        self.adapt = crate::destname::refuses(&dest, &self.spec.remotes) && !crate::destname::same_place(&root, &dest);
        let items = self.sync_items();
        let sources: Vec<PathBuf> = items.iter().map(|(m, _, _)| root.join(m)).collect();
        self.r_scan(&ends, &sources)?;
        if !self.r_room(&ends, &dest) {
            return Ok(());
        }
        self.p.phase = "copy".into();
        self.p.method = "copy".into();
        for (rel, to, expect) in items {
            let (src, target) = (root.join(rel), dest.join(to));
            let (Some(dir), Some(name)) = (target.parent(), target.file_name().and_then(OsStr::to_str)) else { continue };
            let ready = match self.as_compared(&ends, &src, &target, expect)? {
                None => None,
                // a folder is merged into; a server has no bin
                Some((m, old)) if ends.dst.is_remote() || old.is_none_or(|o| o.dir) || self.spec.recycle.is_empty() => Some(m),
                Some((m, _)) => self.old_to_bin(&src, &target).then_some(m),
            };
            let ready = match ready {
                Some(m) => match ends.dst.mkdirs(dir, &dest) {
                    Ok(()) => Some(m),
                    Err(e) if ends.dst.gone(dir, &e) => return Err(self.lost(&e)),
                    Err(e) => {
                        self.error(dir, &e);
                        self.try_again(&src, &target, None);
                        None
                    }
                },
                None => None,
            };
            let Some(meta) = ready else {
                self.files.set(&src, FileState::Failed, &self.last_error);
                self.files.set_below(&src, FileState::Failed, &self.last_error);
                match ends.src.stat(&src) {
                    Ok(m) if m.dir => self.r_skip_tree(&ends, &src),
                    Ok(m) => self.r_skip(m),
                    Err(_) => {}
                }
                continue;
            };
            self.r_item(&ends, &src, Some(meta), dir, name, false, false)?;
        }
        self.p.current.clear();
        (self.p.current_size, self.p.current_done) = (0, 0);
        if self.undated > 0 {
            // their next comparison would find them changed, each time
            self.error_msg(&dest, t!("la data non è stata accettata per {} file: al prossimo confronto risulteranno diversi", "the date was not accepted for {} files: the next comparison will find them different", self.undated));
        }
        Ok(())
    }

    /// Gives files of the right the date of those of the left: their contents are the same.
    pub(super) fn dates(&mut self) -> Step<()> {
        let Some((ends, root, dest)) = self.two_sides() else { return Ok(()) };
        self.p.phase = "dates".into();
        let items = self.sync_items();
        self.p.files_total = items.len() as u64;
        for (rel, to, expect) in items {
            let (src, target) = (root.join(rel), dest.join(to));
            self.p.current = self.display(&target);
            if let Some((now, old)) = self.as_compared(&ends, &src, &target, expect)? {
                if now.dir || old.is_none_or(|o| o.dir) {
                    self.changed_since::<()>(&src);
                } else if let Err(e) = ends.dst.set_date(&target, now.mtime) {
                    if ends.dst.gone(&target, &e) {
                        return Err(self.lost(&e));
                    }
                    self.error(&target, &e);
                }
            }
            self.p.files_done += 1;
        }
        self.p.current.clear();
        Ok(())
    }
}

fn tree<'a>(end: &'a End, root: &'a Path) -> Box<dyn Tree + 'a> {
    if end.is_remote() { Box::new(Server { end, root }) } else { Box::new(compare::Local(root.to_path_buf())) }
}
