//! Copies, moves and deletes where a side is a remote connection. The same
//! engine as between shared folders, with each side either the NAS or a
//! server: no reflinks there, a move between two places is a copy and a
//! delete, and deleting on a server is for good (it has no DSM recycle bin).
//!
//! Paths stay `PathBuf`s; a remote one is `/:<id>/…` and goes to its
//! connection.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::{CHUNK, Cancelled, ConflictInfo, Decision, Engine, FileState, Leaving, Op, Pair, Policy, Seen, Side, Step, hold, in_use};
use crate::jobs::partial::{self, BLOCK, Origin, Sums};
use crate::fsops::describe;
use crate::jobs::writeback::{Behind, Followed};
use crate::remote::{self, Fs};

/// What a copy needs to know of an item, on either side.
#[derive(Clone, Copy)]
pub(super) struct Meta {
    pub(super) dir: bool,
    pub(super) file: bool,
    pub(super) size: u64,
    pub(super) mtime: i64,
    /// a server's folder reached through a link (`remote::Entry::link`): never gone into
    pub(super) link: bool,
}

impl Meta {
    fn side(&self) -> Side {
        Side { size: self.size, mtime: self.mtime, dir: self.dir }
    }
}

/// What is read from either side.
pub(super) trait Source: Read + Seek {}
impl<T: Read + Seek + ?Sized> Source for T {}

/// One side of a job.
pub(super) enum End {
    Local,
    Remote(Box<dyn Fs>),
}

fn parts(path: &Path) -> Vec<String> {
    remote::split_path(path).map(|(_, p)| p).unwrap_or_default()
}

/// Whether a job stays out of a server's folder because it is a link to one. Inside a tree,
/// when the listing says so (`Meta::link`: it may lead back above itself). Where going into
/// it removes things (`removing`: a move, a deletion) the server is asked too (one request a
/// folder), for the item picked itself as well: an SMB listing does not tell a junction, and
/// what it leads to is another folder's. A link picked itself to be copied is followed.
fn linked(end: &End, path: &Path, meta: Meta, top: bool, removing: bool) -> bool {
    meta.dir && ((!top && meta.link) || (removing && end.is_link(path)))
}

fn local_meta(m: &fs::Metadata) -> Meta {
    Meta { dir: m.is_dir(), file: m.is_file(), size: if m.is_file() { m.len() } else { 0 }, mtime: m.mtime(), link: false }
}

fn remote_meta(e: &remote::Entry) -> Meta {
    Meta { dir: e.kind == 'd', file: e.kind == 'f', size: e.size, mtime: e.mtime, link: e.link }
}

impl End {
    fn open(path: &Path, conns: &[remote::Conn]) -> io::Result<End> {
        let Some((id, _)) = remote::split_path(path) else { return Ok(End::Local) };
        let conn = conns.iter().find(|c| c.id == id).ok_or_else(|| io::Error::other(t!("connessione inesistente: è stata eliminata?", "no such connection: was it deleted?")))?;
        Ok(End::Remote(conn.connect()?))
    }

    pub(super) fn stat(&self, p: &Path) -> io::Result<Meta> {
        match self {
            End::Local => fs::symlink_metadata(p).map(|m| local_meta(&m)),
            End::Remote(fs) => fs.stat(&parts(p)).map(|e| remote_meta(&e)),
        }
    }

    /// Whether a folder of a server is a link to one (`Fs::is_link`): its items are the other
    /// folder's, never removed through it. Local listings never follow a link.
    fn is_link(&self, p: &Path) -> bool {
        match self {
            End::Local => false,
            End::Remote(fs) => fs.is_link(&parts(p)),
        }
    }

    /// Whether `e`, met at `path`, means the server is out of reach: it does
    /// not answer about the folder of `path` either.
    pub(super) fn gone(&self, path: &Path, e: &io::Error) -> bool {
        let End::Remote(fs) = self else { return false };
        if !suspicious(e) {
            return false;
        }
        let mut dir = parts(path);
        // below the share, or a server's first folder: both ask the server
        if dir.len() > 2 {
            dir.pop();
        }
        let asked = if dir.len() < 2 { fs.list(&dir).map(drop) } else { fs.stat(&dir).map(drop) };
        asked.is_err_and(|e| suspicious(&e))
    }

    pub(super) fn is_remote(&self) -> bool {
        matches!(self, End::Remote(_))
    }

    /// The items of a folder, sorted by name.
    pub(super) fn list(&self, p: &Path) -> io::Result<Vec<(String, Meta)>> {
        let mut items: Vec<(String, Meta)> = match self {
            End::Local => {
                let mut out = Vec::new();
                for e in fs::read_dir(p)? {
                    let e = e?;
                    // a name that is not UTF-8 cannot go to a server: said by `r_dir`
                    let Ok(name) = e.file_name().into_string() else { continue };
                    match e.metadata() {
                        Ok(m) => out.push((name, local_meta(&m))),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                    }
                }
                out
            }
            End::Remote(fs) => fs.list(&parts(p))?.iter().map(|e| (e.name.clone(), remote_meta(e))).collect(),
        };
        items.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(items)
    }

    /// A file open for reading; of one on a server, also its size and date as
    /// `seen` gives them.
    fn reader_seen(&self, p: &Path) -> io::Result<(Box<dyn Source>, Option<Stamp>)> {
        Ok(match self {
            End::Local => (self.reader(p)?, None),
            End::Remote(fs) => {
                let r = fs.reader(&parts(p))?;
                let at = r.modified();
                let seen = Seen { size: r.len(), mtime: at.div_euclid(10_000_000) };
                (Box::new(r), Some((seen, at.rem_euclid(10_000_000))))
            }
        })
    }

    /// Size and date of a file on a server, the date's fraction of a second
    /// apart: asked by opening it, as the listing `stat` reads may be late.
    pub(super) fn seen(&self, p: &Path) -> io::Result<Option<Stamp>> {
        Ok(self.reader_seen(p)?.1)
    }

    pub(super) fn reader(&self, p: &Path) -> io::Result<Box<dyn Source>> {
        Ok(match self {
            End::Local => Box::new(File::open(p)?),
            End::Remote(fs) => Box::new(fs.reader(&parts(p))?),
        })
    }

    /// A new file; or the rest, from `at` on, of one there already.
    fn writer(&self, p: &Path, at: Option<u64>) -> io::Result<Box<dyn remote::Writer>> {
        Ok(match self {
            End::Local => {
                let file = OpenOptions::new().write(true).create_new(true).mode(0o666).open(p)?;
                // this live job's: another job copying the same name into the same folder leaves it
                hold(&file);
                Box::new(LocalWriter(Followed(file, Behind::new())))
            }
            End::Remote(fs) => fs.writer(&parts(p), at)?,
        })
    }

    /// The folders of `dir` missing below `top`, which is there.
    pub(super) fn mkdirs(&self, dir: &Path, top: &Path) -> io::Result<()> {
        if dir == top || !dir.starts_with(top) || self.stat(dir).is_ok_and(|m| m.dir) {
            return Ok(());
        }
        if let Some(up) = dir.parent() {
            self.mkdirs(up, top)?;
        }
        self.mkdir(dir)
    }

    fn mkdir(&self, p: &Path) -> io::Result<()> {
        match self {
            End::Local => fs::create_dir(p),
            End::Remote(fs) => fs.mkdir(&parts(p)),
        }
    }

    fn remove(&self, p: &Path, dir: bool) -> io::Result<()> {
        match self {
            End::Local if dir => fs::remove_dir(p),
            End::Local => fs::remove_file(p),
            End::Remote(fs) => fs.remove(&parts(p), dir),
        }
    }

    /// Never replaces.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        match self {
            End::Local => crate::fsops::rename_noreplace(from, to),
            End::Remote(fs) => fs.rename(&parts(from), &parts(to)),
        }
    }

    fn set_mtime(&self, p: &Path, mtime: i64) -> io::Result<()> {
        match self {
            End::Local => {
                let path = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())?;
                let times = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }, libc::timespec { tv_sec: mtime as _, tv_nsec: 0 }];
                // SAFETY: a C string and two timespecs
                if unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            }
            End::Remote(fs) => fs.set_mtime(&parts(p), mtime),
        }
    }

    /// Sets the date and looks: some servers say yes and keep their own.
    pub(super) fn set_date(&self, p: &Path, mtime: i64) -> io::Result<()> {
        self.set_mtime(p, mtime)?;
        if crate::compare::same_time(self.stat(p)?.mtime, mtime) {
            return Ok(());
        }
        Err(io::Error::other(t!("la data non è stata accettata", "the date was not accepted")))
    }

    fn space(&self, p: &Path) -> Option<(u64, u64)> {
        match self {
            End::Local => crate::fsops::space(p),
            End::Remote(fs) => fs.space(&parts(p)),
        }
    }

    /// A free name in `dir`: "name (1).ext", "name (2).ext"…
    fn unique(&self, dir: &Path, name: &str, tag: &str) -> PathBuf {
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name, ""),
        };
        let candidate = dir.join(format!("{stem}{tag}{ext}"));
        if self.stat(&candidate).is_err() {
            return candidate;
        }
        (1..).map(|n| dir.join(format!("{stem}{tag} ({n}){ext}"))).find(|p| self.stat(p).is_err()).unwrap()
    }
}

struct LocalWriter(Followed);

impl Write for LocalWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl remote::Writer for LocalWriter {
    fn finish(self: Box<Self>) -> io::Result<()> {
        super::start_writing(&self.0.0);
        Ok(())
    }
}

/// What a large file on a server was when it was opened (one of the NAS is asked itself).
fn r_origin(src: &Path, opened: &Option<Stamp>) -> Option<Origin> {
    match opened {
        Some((seen, part)) => Some(Origin { src: src.to_path_buf(), size: seen.size, mtime: seen.mtime, part: *part, inode: None }),
        None => {
            let file = File::open(src).ok()?;
            let m = file.metadata().ok()?;
            Some(Origin::of(src, &file, &m))
        }
    }
}

/// Size and date of a file on a server when it was opened, the date's fraction
/// of a second apart.
pub(super) type Stamp = (Seen, i64);

/// The two sides of a transfer.
pub(super) struct Ends {
    pub(super) src: End,
    pub(super) dst: End,
    /// a move inside one server, which renamed so far
    renames: Cell<bool>,
    /// the server of the originals was found out of reach
    gone: Cell<bool>,
}

impl Ends {
    pub(super) fn new(src: End, dst: End) -> Self {
        Self { src, dst, renames: Cell::new(false), gone: Cell::new(false) }
    }
}

/// The original of `item` goes, on either side.
fn r_leave(ends: &Ends, item: &Leaving) -> io::Result<()> {
    match ends.src {
        End::Local => super::leave(item),
        End::Remote(_) => {
            // out of reach: not asked again for each of the others
            if ends.gone.get() {
                return Err(io::Error::from(io::ErrorKind::NotConnected));
            }
            let result = r_leave_remote(&ends.src, item);
            if let Err(e) = &result
                && ends.src.gone(&item.src, e)
            {
                ends.gone.set(true);
            }
            result
        }
    }
}

fn r_leave_remote(src: &End, item: &Leaving) -> io::Result<()> {
    if !item.dir {
        match src.seen(&item.src) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
            Ok(now) if now != item.nsec.map(|n| (item.seen, n)) => return Err(super::changed()),
            Ok(_) => {}
        }
    }
    src.remove(&item.src, item.dir)
}

/// Whether an error may be the connection's rather than the server's answer
/// about an item: what the clients cannot name comes as `Other`.
fn suspicious(e: &io::Error) -> bool {
    use io::ErrorKind as K;
    matches!(
        e.kind(),
        K::Other | K::TimedOut | K::ConnectionReset | K::ConnectionAborted | K::ConnectionRefused | K::NotConnected | K::BrokenPipe | K::UnexpectedEof | K::HostUnreachable | K::NetworkUnreachable
    )
}

/// What a server answers of an unfinished copy: `None` when it is no good, an error when
/// it may be the connection that failed.
fn told<T>(answer: io::Result<T>) -> io::Result<Option<T>> {
    match answer {
        Ok(t) => Ok(Some(t)),
        Err(e) if suspicious(&e) => Err(e),
        Err(_) => Ok(None),
    }
}

impl Engine {
    pub(super) fn remote_run(&mut self) -> Step<()> {
        match self.spec.op {
            Op::Copy | Op::Move => self.r_transfer(),
            Op::Delete => self.r_delete(),
            Op::Perms => {
                let Some(end) = self.spec.sources.first().cloned().and_then(|p| self.connect(&p)) else { return Ok(()) };
                self.r_perms(&end)
            }
            // nothing of an interrupted copy is cleaned on a server
            // nor does it come here: no path of it is a source
            Op::Cleanup | Op::Forget => Ok(()),
            Op::Compress | Op::Extract => {
                self.fatal = Some(t!("archivi: copia prima i file sul NAS", "archives: copy the files to the NAS first"));
                Ok(())
            }
            Op::Sync => self.r_sync(),
            Op::Compare => self.compare(),
            Op::Dates => self.dates(),
        }
    }

    pub(super) fn connect(&mut self, path: &Path) -> Option<End> {
        match End::open(path, &self.spec.remotes) {
            Ok(end) => Some(end),
            Err(e) => {
                self.fatal = Some(t!("connessione al server non riuscita: {}", "cannot connect to the server: {}", describe(&e)));
                None
            }
        }
    }

    /// Stops the job: a server is out of reach, the next items would only wait
    /// for it one by one. `Cancelled` carries it up; the job ends failed.
    pub(super) fn lost(&mut self, e: &io::Error) -> Cancelled {
        self.fatal = Some(t!("il server non risponde più: {}", "the server no longer answers: {}", describe(e)));
        Cancelled
    }

    fn r_transfer(&mut self) -> Step<()> {
        let Some(dest) = self.spec.dest.clone() else {
            self.fatal = Some(t!("manca la destinazione", "no destination"));
            return Ok(());
        };
        let sources = self.spec.sources.clone();
        let moving = self.spec.op == Op::Move;
        // no source left (each refused one said so already): nothing to copy
        let Some(first) = sources.first() else { return Ok(()) };
        let Some(src) = self.connect(first) else { return Ok(()) };
        let Some(dst) = self.connect(&dest) else { return Ok(()) };
        // a move inside one server is a rename where the server can
        let same_server = moving && remote::is_remote(&dest) && remote::split_path(first).map(|x| x.0) == remote::split_path(&dest).map(|x| x.0);
        let ends = Ends { src, dst, renames: Cell::new(same_server), gone: Cell::new(false) };

        match ends.dst.stat(&dest) {
            Ok(m) if m.dir => {}
            Ok(_) => {
                self.fatal = Some(t!("la destinazione non è una cartella", "the destination is not a folder"));
                return Ok(());
            }
            Err(e) => {
                self.fatal = Some(t!("destinazione: {}", "destination: {}", describe(&e)));
                return Ok(());
            }
        }
        for s in &sources {
            if dest.starts_with(s) && ends.src.stat(s).is_ok_and(|m| m.dir) {
                self.fatal = Some(t!("non si può copiare o spostare «{}» dentro sé stessa", "“{}” cannot be copied or moved into itself", self.display(s)));
                return Ok(());
            }
        }

        if !self.spec.pairs.is_empty() {
            return self.r_second_try(&ends, &dest);
        }
        let mut slow = Vec::new();
        if same_server {
            self.p.phase = "move".into();
            self.p.method = "rename".into();
            self.p.files_total = sources.len() as u64;
            for s in sources {
                self.checkpoint()?;
                if s.file_name().is_none() {
                    continue;
                }
                let target = dest.join(self.top_name(&s, &dest, |_| Vec::new()));
                // there already: "overwrite" would remove the only copy
                if s == target {
                    self.p.skipped += 1;
                    self.p.files_done += 1;
                    continue;
                }
                self.p.current = self.display(&s);
                match ends.dst.rename(&s, &target) {
                    Ok(()) => {
                        self.p.files_done += 1;
                        self.p.instant += 1;
                        self.files.add(&s, self.display(&s), 0);
                        self.files.set(&s, FileState::Done, "");
                    }
                    Err(e) if ends.dst.gone(&s, &e) => return Err(self.lost(&e)),
                    Err(_) => slow.push(s),
                }
            }
            if slow.is_empty() {
                return Ok(());
            }
            self.p.files_total = self.p.files_done;
        } else {
            slow = sources;
        }

        self.r_scan(&ends, &slow)?;
        if !self.r_room(&ends, &dest) {
            return Ok(());
        }
        self.p.phase = if moving { "move" } else { "copy" }.into();
        self.p.method = "copy".into();
        let result = (|| {
            for s in &slow {
                if s.file_name().is_none_or(|n| n.to_str().is_none()) {
                    continue;
                }
                let name = self.top_name(s, &dest, |d| ends.src.list(d).unwrap_or_default().into_iter().map(|(n, _)| n).collect()).to_string_lossy().into_owned();
                self.r_item(&ends, s, None, &dest, &name, moving, true)?;
            }
            Ok(())
        })();
        self.let_go(&|item| r_leave(&ends, item));
        if result.is_err() {
            // the folders this job made and left empty go; remove_dir keeps the others
            for d in std::mem::take(&mut self.made_dirs).iter().rev() {
                // a server out of reach is not asked for each of them
                if ends.dst.remove(d, true).is_err_and(|e| ends.dst.gone(d, &e)) {
                    break;
                }
            }
        }
        self.p.current.clear();
        self.p.current_size = 0;
        self.p.current_done = 0;
        result
    }

    pub(super) fn r_room(&mut self, ends: &Ends, dest: &Path) -> bool {
        // renamed inside one share: no data to make room for
        let share = |p: &Path| parts(p).into_iter().next();
        if ends.renames.get() && self.spec.sources.iter().all(|s| share(s) == share(dest)) {
            return true;
        }
        match ends.dst.space(dest) {
            Some((free, _)) if free.saturating_add(self.already()) < self.p.bytes_total => {
                self.fatal = Some(t!("spazio insufficiente: servono {}, liberi {}", "not enough space: {} needed, {} free", super::human(self.p.bytes_total), super::human(free)));
                false
            }
            _ => true,
        }
    }

    /// `second_try` where a side is a server.
    fn r_second_try(&mut self, ends: &Ends, dest: &Path) -> Step<()> {
        let moving = self.spec.op == Op::Move;
        let (kept, pairs): (Vec<Pair>, Vec<Pair>) = self.spec.pairs.clone().into_iter().partition(|p| p.copied.is_some());
        let sources: Vec<PathBuf> = pairs.iter().map(|p| p.src.clone()).collect();
        self.r_scan(ends, &sources)?;
        if !self.r_room(ends, dest) {
            return Ok(());
        }
        self.p.files_total += kept.len() as u64;
        self.p.phase = if moving { "move" } else { "copy" }.into();
        self.p.method = "copy".into();
        let result: Step<()> = pairs.iter().try_for_each(|p| {
            let (Some(dir), Some(name)) = (p.dst.parent(), p.dst.file_name().and_then(|n| n.to_str())) else { return Ok(()) };
            if let Err(e) = ends.dst.mkdirs(dir, dest) {
                if ends.dst.gone(dir, &e) {
                    return Err(self.lost(&e));
                }
                self.error(&p.src, &e);
                self.try_again(&p.src, &p.dst, None);
                self.files.set(&p.src, FileState::Failed, &self.last_error);
                self.files.set_below(&p.src, FileState::Failed, &self.last_error);
                match ends.src.stat(&p.src) {
                    Ok(m) if m.dir => self.r_skip_tree(ends, &p.src),
                    Ok(m) => self.r_skip(m),
                    Err(_) => {}
                }
                return Ok(());
            }
            let top = self.spec.roots.contains(&p.src);
            self.adapt = self.adapts(&p.src, dest);
            self.r_item(ends, &p.src, None, dir, name, moving, top)
        });
        self.let_go(&|item| r_leave(ends, item));
        result?;
        for p in kept {
            self.checkpoint()?;
            self.p.current = self.display(&p.src);
            let sides = ends.src.stat(&p.src).ok().zip(ends.dst.stat(&p.dst).ok());
            let same = sides.is_some_and(|(a, b)| {
                let now = match ends.src.seen(&p.src) {
                    _ if !a.file || !b.file => return false,
                    Ok(Some((now, _))) => now,
                    Ok(None) => Seen { size: a.size, mtime: a.mtime },
                    Err(_) => return false,
                };
                p.copied == Some(now) && now.size == b.size
            });
            self.remove_kept(&p, same, |p| ends.src.remove(p, false));
        }
        if moving {
            self.empty_folders(|d| ends.src.remove(d, true));
        }
        self.p.current.clear();
        self.p.current_size = 0;
        self.p.current_done = 0;
        Ok(())
    }

    pub(super) fn r_scan(&mut self, ends: &Ends, sources: &[PathBuf]) -> Step<()> {
        self.p.phase = "scan".into();
        self.p.scanning = true;
        let mut stack: Vec<(PathBuf, Option<Meta>)> = sources.iter().rev().map(|s| (s.clone(), None)).collect();
        let mut seen = 0u64;
        while let Some((path, meta)) = stack.pop() {
            seen += 1;
            if seen.is_multiple_of(64) {
                self.checkpoint()?;
            }
            let top = meta.is_none();
            let meta = match meta.map_or_else(|| ends.src.stat(&path), Ok) {
                Ok(meta) => meta,
                Err(e) if ends.src.gone(&path, &e) => return Err(self.lost(&e)),
                // said when its turn comes (`r_item`)
                Err(_) => continue,
            };
            if linked(&ends.src, &path, meta, top, self.spec.op == Op::Move) {
                // not gone into: one item, refused when its turn comes (`r_item`)
                self.p.files_total += 1;
                self.files.add(&path, self.display(&path), 0);
            } else if meta.dir {
                self.p.dirs += 1;
                self.files.add_dir(&path);
                match ends.src.list(&path) {
                    Ok(items) => stack.extend(items.into_iter().rev().map(|(n, m)| (path.join(n), Some(m)))),
                    Err(e) if ends.src.gone(&path, &e) => return Err(self.lost(&e)),
                    // said when its turn comes (`r_dir`)
                    Err(_) => {}
                }
            } else {
                self.p.files_total += 1;
                self.p.bytes_total += meta.size;
                self.files.add(&path, self.display(&path), meta.size);
            }
        }
        self.p.scanning = false;
        self.emit_progress(true);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn r_item(&mut self, ends: &Ends, src: &Path, meta: Option<Meta>, dest_dir: &Path, name: &str, moving: bool, top: bool) -> Step<()> {
        self.checkpoint()?;
        if self.away(src, &dest_dir.join(name)) {
            return Ok(());
        }
        if self.leave_due() {
            self.let_go(&|item| r_leave(ends, item));
        }
        let (mark, out) = self.begin(src);
        if out {
            if let Some(m) = meta.or_else(|| ends.src.stat(src).ok()) {
                self.r_skip(m);
            }
            return Ok(());
        }
        let renamed = self.renamed(src, OsStr::new(name));
        let fresh = renamed && top && ends.dst.stat(&dest_dir.join(name)).is_err();
        self.r_item_in(ends, src, meta, dest_dir, name, moving, top)?;
        let state = self.settle(src, &dest_dir.join(name), mark);
        if renamed {
            self.note_name(src, name, state, top.then_some(fresh));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn r_item_in(&mut self, ends: &Ends, src: &Path, meta: Option<Meta>, dest_dir: &Path, name: &str, moving: bool, top: bool) -> Step<()> {
        let meta = match meta.map(Ok).unwrap_or_else(|| ends.src.stat(src)) {
            Ok(m) => m,
            Err(e) if ends.src.gone(src, &e) => return Err(self.lost(&e)),
            Err(e) => {
                self.error(src, &e);
                return Ok(());
            }
        };
        let mut target = dest_dir.join(name);
        if moving && target == src {
            // there already: replaced and then removed as the original, nothing would be left
            if meta.dir { self.r_skip_tree(ends, src) } else { self.r_skip(meta) }
            return Ok(());
        }
        if top && !moving && target == src {
            target = ends.dst.unique(dest_dir, name, &t!(" - Copia", " - Copy"));
        }
        self.p.current = self.display(src);
        self.p.current_size = meta.size;
        self.p.current_done = 0;
        let existing = match ends.dst.stat(&target) {
            Ok(m) => Some(m),
            Err(e) if ends.dst.gone(&target, &e) => return Err(self.lost(&e)),
            Err(_) => None,
        };
        if meta.dir {
            // a link to a folder inside the tree may lead back above itself (a copy without
            // end), and a move removes what it copied: through a link that would empty the
            // folder the link leads to. A link picked itself is copied as the folder it shows
            if linked(&ends.src, src, meta, top, moving) {
                self.error_msg(src, t!("un collegamento a una cartella non si segue: copia o sposta la cartella a cui porta", "a link to a folder is not followed: copy or move the folder it leads to"));
                self.p.skipped += 1;
                self.p.files_done += 1;
                return Ok(());
            }
            return self.r_dir(ends, src, meta, &target, existing, moving);
        }
        if !meta.file {
            self.error_msg(src, t!("collegamento o file speciale: saltato", "link or special file: skipped"));
            self.r_skip(meta);
            return Ok(());
        }
        let mut replace = false;
        if let Some(old) = existing {
            // the answer may take hours: what moved so far is over with first
            if self.policy() == Policy::Ask {
                self.let_go(&|item| r_leave(ends, item));
            }
            match self.r_decide(ends, src, meta, &target, old)? {
                Decision::Skip => {
                    self.r_skip(meta);
                    return Ok(());
                }
                Decision::Rename(other) => {
                    self.put_beside(src, &other);
                    target = other;
                }
                Decision::Overwrite => {
                    if old.dir {
                        self.error_msg(src, t!("al suo posto c'è una cartella con lo stesso nome", "a folder with the same name is in its place"));
                        self.r_skip(meta);
                        return Ok(());
                    }
                    replace = true;
                }
            }
        }
        // inside one server, into a folder already there: a rename too, no data back and forth
        if moving && !replace && ends.renames.get() {
            match ends.dst.rename(src, &target) {
                Ok(()) => {
                    self.p.method = "rename".into();
                    self.p.instant += 1;
                    self.p.files_done += 1;
                    self.free(meta.size);
                    self.unverified(meta.size);
                    return Ok(());
                }
                Err(e) if ends.dst.gone(src, &e) => return Err(self.lost(&e)),
                // not between these two places (another share, another disk): copied
                Err(_) => ends.renames.set(false),
            }
        }
        self.p.method = "copy".into();
        let nsec = if moving && !ends.src.is_remote() { fs::symlink_metadata(src).ok().map(|m| m.mtime_nsec()) } else { None };
        match self.r_file(ends, src, meta, &target, replace) {
            Ok(opened) => {
                self.p.files_done += 1;
                if !ends.dst.is_remote() {
                    self.finished(src, &target);
                }
                if moving {
                    let (seen, nsec) = match opened {
                        Some((seen, part)) => (seen, Some(part)),
                        None => (Seen { size: meta.size, mtime: meta.mtime }, nsec),
                    };
                    let item = Leaving { src: src.to_path_buf(), target, dir: false, seen, nsec };
                    if ends.dst.is_remote() {
                        // the server confirmed the file when it was closed
                        let result = r_leave(ends, &item);
                        self.left(&item, result);
                    } else {
                        self.leave_later(item);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(Cancelled),
            Err(e) if ends.src.gone(src, &e) || ends.dst.gone(&target, &e) => return Err(self.lost(&e)),
            Err(e) => {
                self.error(src, &e);
                self.p.files_done += 1;
            }
        }
        Ok(())
    }

    pub(super) fn r_skip(&mut self, meta: Meta) {
        self.p.skipped += 1;
        self.p.files_done += 1;
        self.p.bytes_done += meta.size;
        self.p.bytes_free += meta.size;
    }

    pub(super) fn r_skip_tree(&mut self, ends: &Ends, root: &Path) {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for (n, m) in ends.src.list(&dir).unwrap_or_default() {
                if m.dir && m.link {
                    // counted as one item by the scan, never gone into
                    self.p.skipped += 1;
                    self.p.files_done += 1;
                } else if m.dir {
                    stack.push(dir.join(n));
                } else {
                    self.r_skip(m);
                }
            }
        }
    }

    fn r_dir(&mut self, ends: &Ends, src: &Path, meta: Meta, target: &Path, existing: Option<Meta>, moving: bool) -> Step<()> {
        let mut target = target.to_path_buf();
        match existing {
            Some(old) if old.dir => {} // merge into it
            Some(old) => match self.r_decide(ends, src, meta, &target, old)? {
                Decision::Skip => {
                    self.r_skip_tree(ends, src);
                    return Ok(());
                }
                Decision::Rename(other) => {
                    self.put_beside(src, &other);
                    target = other;
                }
                Decision::Overwrite => {
                    if let Err(e) = ends.dst.remove(&target, false) {
                        self.error(src, &e);
                        self.r_skip_tree(ends, src);
                        return Ok(());
                    }
                }
            },
            None => {}
        }
        let created = ends.dst.stat(&target).is_err();
        if created {
            if let Err(e) = ends.dst.mkdir(&target) {
                if ends.dst.gone(&target, &e) {
                    return Err(self.lost(&e));
                }
                self.error(src, &e);
                self.r_skip_tree(ends, src);
                return Ok(());
            }
            self.made_dirs.push(target.clone());
        }
        let children = match ends.src.list(src) {
            Ok(c) => c,
            Err(e) if ends.src.gone(src, &e) => return Err(self.lost(&e)),
            Err(e) => {
                self.error(src, &e);
                return Ok(());
            }
        };
        // what cannot be named on a server is said, not dropped
        if !ends.src.is_remote()
            && let Ok(items) = fs::read_dir(src)
        {
            for name in items.flatten().map(|i| i.file_name()).filter(|n| n.to_str().is_none()) {
                self.error_msg(&src.join(name), t!("il nome non è testo valido (UTF-8): non si può copiare su un server", "the name is not valid text (UTF-8): it cannot be copied to a server"));
            }
        }
        let names = if self.adapt { crate::destname::fit_all(children.iter().map(|(n, _)| n.as_str())) } else { HashMap::new() };
        for (name, m) in children {
            self.r_item(ends, &src.join(&name), Some(m), &target, names.get(&name).unwrap_or(&name), moving, false)?;
        }
        if created {
            let _ = ends.dst.set_mtime(&target, meta.mtime);
        }
        if moving {
            let item = Leaving { src: src.to_path_buf(), target, dir: true, seen: Seen { size: 0, mtime: meta.mtime }, nsec: None };
            if self.leaving.is_empty() {
                let result = r_leave(ends, &item);
                self.left(&item, result);
            } else {
                // after the files in it
                self.leaving.push(item);
            }
        }
        Ok(())
    }

    fn r_decide(&mut self, ends: &Ends, src: &Path, meta: Meta, target: &Path, old: Meta) -> Step<Decision> {
        let dir = target.parent().unwrap_or(Path::new("/")).to_path_buf();
        let name = target.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let policy = match self.policy() {
            Policy::Ask => {
                self.conflicts += 1;
                let info = ConflictInfo {
                    id: self.conflicts,
                    name: name.clone(),
                    path: self.display(src),
                    source: meta.side(),
                    target: old.side(),
                    rename_to: ends.dst.unique(&dir, &name, "").file_name().unwrap_or_default().to_string_lossy().into_owned(),
                };
                self.ask_info(info)?
            }
            p => p,
        };
        Ok(match policy {
            Policy::Skip => Decision::Skip,
            Policy::Overwrite => Decision::Overwrite,
            Policy::Rename | Policy::Ask => Decision::Rename(ends.dst.unique(&dir, &name, "")),
            Policy::Newer => {
                if meta.mtime > old.mtime {
                    Decision::Overwrite
                } else {
                    Decision::Skip
                }
            }
        })
    }

    /// Through a hidden temporary name beside the target, renamed into
    /// place when complete.
    fn r_file(&mut self, ends: &Ends, src: &Path, meta: Meta, target: &Path, replace: bool) -> io::Result<Option<Stamp>> {
        let part = self.part_for(src, target);
        let (mut input, opened) = ends.src.reader_seen(src)?;
        // the temporary file another live job holds is that job's, never taken away
        if !ends.dst.is_remote() && in_use(&part) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let origin = if meta.size >= BLOCK { r_origin(src, &opened) } else { None };
        // whether the two folders are one, reached by two ways (two connections to a server,
        // the NAS's own share): the temporary file then shows up beside the original, and to
        // replace that and then remove it would leave nothing
        let twin = src.with_file_name(part.file_name().unwrap_or_default());
        let before = self.record(&part, origin.as_ref()).is_some();
        if !before {
            let _ = ends.dst.remove(&part, false);
        }
        let look = replace && self.spec.op == Op::Move && (before || ends.src.stat(&twin).is_err());
        let (mut output, sums) = self.r_open_part(ends, &part, origin.as_ref())?;
        let begun = !sums.is_empty();
        let result = self.r_fill(&mut *input, &mut *output, &part, origin.clone(), sums);
        drop(input);
        let result = result.and_then(|sums| {
            self.flushing(true);
            let ended = output.finish();
            self.flushing(false);
            ended?;
            if self.spec.verify {
                let mut back = ends.dst.reader(&part)?;
                self.read_back(&mut *back, meta.size, &sums)?;
            }
            Ok(())
        });
        if let Err(e) = result {
            return Err(self.unfinished(e, || {
                let _ = ends.dst.remove(&part, false);
            }));
        }
        let result = (|| {
            if begun && ends.src.reader_seen(src).ok().and_then(|(_, s)| r_origin(src, &s)) != origin {
                return Err(io::Error::other(t!("l'originale è cambiato durante la copia", "the original changed while it was copied")));
            }
            if self.spec.op != Op::Sync {
                let _ = ends.dst.set_mtime(&part, meta.mtime);
            } else if ends.dst.set_date(&part, meta.mtime).is_err() {
                self.undated += 1;
            }
            if look {
                match ends.src.stat(&twin) {
                    Ok(_) => return Err(io::Error::other(t!("è già in questa cartella, raggiunta per un'altra via: non spostato", "it is in this folder already, reached by another way: not moved"))),
                    Err(e) if suspicious(&e) => return Err(e),
                    Err(_) => {}
                }
            }
            if replace { self.r_replace(ends, &part, target) } else { ends.dst.rename(&part, target) }
        })();
        if result.is_err() {
            let _ = ends.dst.remove(&part, false);
        }
        self.whole();
        result.map(|()| opened)
    }

    /// `open_part`, where a side is a server. On a server what is there is believed up to
    /// the block before its end, and only that is read again: reading all of it would cost
    /// as much as sending it. A copy with verification checks it all at the end; a move,
    /// whose original goes, reads it all now.
    fn r_open_part(&mut self, ends: &Ends, part: &Path, origin: Option<&Origin>) -> io::Result<(Box<dyn remote::Writer>, Vec<String>)> {
        if !ends.dst.is_remote() {
            let (file, sums) = self.open_part(part, origin)?;
            let mut behind = Behind::new();
            behind.hole(&file, sums.len() as u64 * BLOCK)?;
            return Ok((Box::new(LocalWriter(Followed(file, behind))), sums));
        }
        if let Some(mut record) = self.record(part, origin)
            && let Some(there) = told(ends.dst.stat(part))?
        {
            let blocks = (there.size / BLOCK).min(record.sums.len() as u64);
            if there.file && there.size <= record.origin.size && blocks > 0 {
                self.p.step = "resume".into();
                self.emit_progress(true);
                record.sums.truncate(blocks as usize);
                let from = if self.spec.op == Op::Move { 0 } else { blocks as usize - 1 };
                let good = self.r_good_blocks(ends, part, from, &record.sums);
                self.p.step.clear();
                let good = good?;
                if good > from {
                    record.sums.truncate(good);
                    let at = good as u64 * BLOCK;
                    return Ok((ends.dst.writer(part, Some(at))?, record.sums));
                }
            }
        }
        let _ = ends.dst.remove(part, false);
        Ok((ends.dst.writer(part, None)?, Vec::new()))
    }

    /// Reads the blocks of a file on a server again, those before `from` taken as good; how
    /// many are, from its start. An error when the job is cancelled or the connection fails:
    /// what is there may well be good, and stays for the next try.
    fn r_good_blocks(&mut self, ends: &Ends, part: &Path, from: usize, want: &[String]) -> io::Result<usize> {
        self.buf.resize(CHUNK, 0);
        let Some(mut file) = told(ends.dst.reader(part))? else { return Ok(from) };
        if told(file.seek(io::SeekFrom::Start(from as u64 * BLOCK)))?.is_none() {
            return Ok(from);
        }
        self.free(from as u64 * BLOCK);
        let mut good = from;
        let mut sums = Sums::default();
        while good < want.len() {
            let Some(n @ 1..) = told(file.read(&mut self.buf))? else { break };
            sums.add(&self.buf[..n]);
            // a read can end inside the next block
            while let Some(sum) = sums.list.get(good - from) {
                if want.get(good) != Some(sum) {
                    return Ok(self.r_checked(from, good));
                }
                self.free(BLOCK);
                good += 1;
            }
            self.emit_progress(false);
            self.stop()?;
        }
        Ok(self.r_checked(from, good))
    }

    /// The blocks believed without reading count only when one after them is good.
    fn r_checked(&mut self, from: usize, good: usize) -> usize {
        if good == from {
            let n = from as u64 * BLOCK;
            self.p.bytes_done -= n;
            self.p.bytes_free -= n;
            self.p.current_done -= n;
        }
        good
    }

    /// Puts the finished `part` in the place of `target`: in one step on the
    /// NAS, through a hidden name on a server, where a rename never replaces.
    /// The old file goes only once the new one has its name.
    fn r_replace(&mut self, ends: &Ends, part: &Path, target: &Path) -> io::Result<()> {
        if !ends.dst.is_remote() {
            return fs::rename(part, target);
        }
        let aside = target.with_file_name(crate::names::part_os(target.file_name().unwrap_or_default(), "synofile-old"));
        // left by a copy cut short, the file it stands for being there
        let _ = ends.dst.remove(&aside, false);
        ends.dst.rename(target, &aside)?;
        if let Err(e) = ends.dst.rename(part, target) {
            return Err(match ends.dst.rename(&aside, target) {
                Ok(()) => e,
                Err(_) => io::Error::other(t!("non sostituito, e il file di prima è rimasto con il nome «{}»: {}", "not replaced, and the file that was there is now named “{}”: {}", self.display(&aside), describe(&e))),
            });
        }
        if let Err(e) = ends.dst.remove(&aside, false) {
            self.error_msg(target, t!("copiato, ma il file di prima non si cancella e resta come «{}»: {}", "copied, but the file that was there cannot be deleted and stays as “{}”: {}", self.display(&aside), describe(&e)));
        }
        Ok(())
    }

    /// Streams the bytes, from the end of the blocks there already; with verification on,
    /// returns the sums of them all.
    fn r_fill(&mut self, input: &mut dyn Source, output: &mut dyn remote::Writer, part: &Path, origin: Option<Origin>, sums: Vec<String>) -> io::Result<Vec<String>> {
        self.buf.resize(CHUNK, 0);
        let large = origin.is_some();
        if !sums.is_empty() {
            input.seek(io::SeekFrom::Start(sums.len() as u64 * BLOCK))?;
        }
        if let Some(origin) = origin {
            let remote = remote::is_remote(part);
            let dir = part.parent().filter(|_| !remote);
            if remote || dir.and_then(|d| File::open(d).ok()).is_some_and(|d| partial::rereads(&d)) {
                self.resumable(part, origin, dir.and_then(partial::disk_of), &sums);
            }
        }
        let mut sums = Sums::after(sums);
        loop {
            let n = input.read(&mut self.buf)?;
            if n == 0 {
                return Ok(sums.finish());
            }
            output.write_all(&self.buf[..n])?;
            if large || self.spec.verify {
                let before = sums.list.len();
                sums.add(&self.buf[..n]);
                if large && sums.list.len() > before {
                    // what is on its way to a server is not there yet
                    output.flush()?;
                    let local = if remote::is_remote(part) { None } else { File::open(part).ok() };
                    self.blocks_written(&sums, local.as_ref())?;
                }
            }
            self.advance(n as u64);
            self.stop()?;
        }
    }

    /// The unfinished copies on a server go (`Engine::forget`).
    pub(super) fn r_forget(&mut self) {
        for r in self.spec.resume.clone() {
            let ours = r.part.file_name().and_then(OsStr::to_str).is_some_and(|n| n.starts_with('.') && n.ends_with(super::PART_TAG));
            if !ours || !remote::is_remote(&r.part) {
                continue;
            }
            let Ok(end) = End::open(&r.part, &self.spec.remotes) else { continue };
            let gone = match end.stat(&r.part) {
                Ok(m) => m.file && end.remove(&r.part, false).is_ok(),
                Err(e) => e.kind() == io::ErrorKind::NotFound,
            };
            if gone {
                super::emit(&super::Event::Whole { part: r.part });
            }
        }
    }

    fn r_delete(&mut self) -> Step<()> {
        let sources = self.spec.sources.clone();
        let Some(first) = sources.first() else { return Ok(()) };
        let Some(end) = self.connect(first) else { return Ok(()) };
        let expect: HashMap<PathBuf, Seen> = sources.iter().cloned().zip(&self.spec.expect).filter_map(|(s, e)| Some((s, e.src?))).collect();
        let mut last = None;
        self.p.phase = "delete".into();
        self.p.method = "delete".into();
        self.p.scanning = true;
        // (path, is a folder, its items already removed)
        let mut todo: Vec<(PathBuf, bool, bool)> = Vec::new();
        let mut total = 0u64;
        let mut stack: Vec<(PathBuf, Option<Meta>)> = sources.iter().map(|s| (s.clone(), None)).collect();
        // count first, so the bar means something; deepest last
        while let Some((path, meta)) = stack.pop() {
            total += 1;
            if total.is_multiple_of(64) {
                self.p.files_total = total;
                self.checkpoint()?;
            }
            let top = meta.is_none();
            let meta = match meta.map_or_else(|| end.stat(&path), Ok) {
                // as it was when that was decided, or it stays
                Ok(meta) if top && !meta.dir && expect.get(&path).is_some_and(|s| *s != Seen { size: meta.size, mtime: meta.mtime }) => {
                    self.error_msg(&path, t!("è cambiato nel frattempo: resta dov'è", "it changed meanwhile: it stays where it is"));
                    self.delete_failed(&path, &mut last);
                    continue;
                }
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) if end.gone(&path, &e) => return Err(self.lost(&e)),
                Err(e) => {
                    self.error(&path, &e);
                    self.delete_failed(&path, &mut last);
                    continue;
                }
            };
            // a link to a folder goes as the link it is: what it leads to is not this job's
            let folder = meta.dir && !linked(&end, &path, meta, top, true);
            todo.push((path.clone(), folder, false));
            if folder {
                match end.list(&path) {
                    Ok(items) => stack.extend(items.into_iter().map(|(n, m)| (path.join(n), Some(m)))),
                    Err(e) if end.gone(&path, &e) => return Err(self.lost(&e)),
                    Err(e) => {
                        self.error(&path, &e);
                        self.delete_failed(&path, &mut last);
                    }
                }
            }
        }
        self.p.scanning = false;
        self.p.files_total = todo.len() as u64;
        // children come after their folder: remove from the end
        while let Some((path, dir, _)) = todo.pop() {
            self.checkpoint()?;
            self.p.current = self.display(&path);
            match end.remove(&path, dir) {
                Err(e) if end.gone(&path, &e) => return Err(self.lost(&e)),
                Err(e) if !(dir && e.raw_os_error() == Some(libc::ENOTEMPTY)) => {
                    self.error(&path, &e);
                    self.delete_failed(&path, &mut last);
                }
                _ => {}
            }
            self.p.files_done += 1;
        }
        Ok(())
    }
}

/// An item whose permissions are to change: whether it is inside a folder picked and, for a
/// folder left for after its contents, its mode.
type Left = (PathBuf, bool, Option<u32>);

impl Engine {
    fn r_perms(&mut self, end: &End) -> Step<()> {
        let (Some(change), End::Remote(server)) = (self.spec.mode, end) else { return Ok(()) };
        self.p.phase = "perms".into();
        let mut last = None;
        // the next one is the last; a folder comes back once what is in it is done
        let mut left: Vec<Left> = self.spec.sources.iter().rev().map(|p| (p.clone(), false, None)).collect();
        while let Some((path, inner, known)) = left.pop() {
            self.p.files_total = self.p.files_done + left.len() as u64 + 1;
            self.p.current = self.display(&path);
            self.checkpoint()?;
            let at = parts(&path);
            let mut deep = false;
            let result = match known {
                Some(old) => server.set_mode(&at, change.of(old, true, inner)),
                None => server.mode(&at).and_then(|(old, kind)| {
                    // a link has none of its own: they would be those of what it leads to
                    if kind == 'l' {
                        self.p.skipped += u64::from(!inner);
                        return Ok(());
                    }
                    let new = change.of(old, kind == 'd', inner);
                    deep = kind == 'd' && change.deep;
                    // a folder its owner will not be able to enter: after what is in it
                    if deep && new & 0o500 != 0o500 {
                        left.push((path.clone(), inner, Some(old)));
                        return Ok(());
                    }
                    if new == old { Ok(()) } else { server.set_mode(&at, new) }
                }),
            };
            let after = left.last().is_some_and(|(p, ..)| *p == path);
            let listed = if deep { end.list(&path) } else { Ok(Vec::new()) };
            for e in [result.err(), listed.as_ref().err().map(|e| e.raw_os_error().map_or_else(|| io::Error::new(e.kind(), e.to_string()), io::Error::from_raw_os_error))].into_iter().flatten() {
                if end.gone(&path, &e) {
                    return Err(self.lost(&e));
                }
                self.error(&path, &e);
                self.delete_failed(&path, &mut last);
            }
            left.extend(listed.unwrap_or_default().into_iter().rev().map(|(n, _)| (path.join(n), true, None)));
            self.p.files_done += u64::from(!after);
        }
        self.p.files_total = self.p.files_done;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Condvar, Mutex};

    use super::*;
    use crate::remote::{Entry, Reader, Writer};

    /// A server in memory: its files (folders are what the paths imply), and
    /// whether it still answers.
    #[derive(Clone, Default)]
    struct Server {
        disk: Arc<Mutex<BTreeMap<Vec<String>, Vec<u8>>>>,
        dead: Arc<Mutex<bool>>,
        stuck: Arc<Mutex<bool>>,
        /// permissions (644 and 755 when not here), and the changes in their order
        modes: Arc<Mutex<BTreeMap<Vec<String>, u32>>>,
        changes: Arc<Mutex<Vec<String>>>,
    }

    struct Out(Server, Vec<String>, Vec<u8>);

    impl Write for Out {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.2.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Writer for Out {
        fn finish(self: Box<Self>) -> io::Result<()> {
            self.0.disk.lock().unwrap().insert(self.1.clone(), self.2.clone());
            Ok(())
        }
    }

    struct In(io::Cursor<Vec<u8>>);

    impl Read for In {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.0.read(b)
        }
    }

    impl io::Seek for In {
        fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    impl Reader for In {
        fn len(&self) -> u64 {
            self.0.get_ref().len() as u64
        }
        fn modified(&self) -> i64 {
            // "edited" stands for a later date, by less than a second
            if self.0.get_ref().starts_with(b"edit") { 5 } else { 0 }
        }
    }

    impl Server {
        fn up(&self) -> io::Result<()> {
            if *self.dead.lock().unwrap() { Err(io::Error::other("client disconnected")) } else { Ok(()) }
        }
        fn names(&self) -> Vec<String> {
            self.disk.lock().unwrap().iter().map(|(p, d)| format!("{}={}", p.join("/"), String::from_utf8_lossy(d))).collect()
        }
    }

    impl Fs for Server {
        fn list(&self, dir: &[String]) -> io::Result<Vec<Entry>> {
            self.up()?;
            let names: std::collections::BTreeSet<String> = self.disk.lock().unwrap().keys().filter(|p| p.len() > dir.len() && p.starts_with(dir)).map(|p| p[dir.len()].clone()).collect();
            names.into_iter().map(|n| self.stat(&[dir, &[n]].concat())).collect()
        }
        fn stat(&self, path: &[String]) -> io::Result<Entry> {
            self.up()?;
            let disk = self.disk.lock().unwrap();
            let entry = |kind, size| Entry { name: path.last().cloned().unwrap_or_default(), kind, size, mtime: 0, mode: 0, link: false };
            match disk.get(path) {
                Some(d) => Ok(entry('f', d.len() as u64)),
                None if path.len() < 3 && path.last().is_none_or(|n| !n.contains('.')) || disk.keys().any(|p| p.starts_with(path)) => Ok(entry('d', 0)),
                None => Err(remote::errno(libc::ENOENT)),
            }
        }
        fn reader(&self, path: &[String]) -> io::Result<Box<dyn Reader>> {
            self.up()?;
            let data = self.disk.lock().unwrap().get(path).cloned().ok_or_else(|| remote::errno(libc::ENOENT))?;
            Ok(Box::new(In(io::Cursor::new(data))))
        }
        fn writer(&self, path: &[String], _: Option<u64>) -> io::Result<Box<dyn Writer>> {
            self.up()?;
            self.disk.lock().unwrap().insert(path.to_vec(), Vec::new());
            Ok(Box::new(Out(self.clone(), path.to_vec(), Vec::new())))
        }
        fn mkdir(&self, _: &[String]) -> io::Result<()> {
            self.up()
        }
        fn rename(&self, from: &[String], to: &[String]) -> io::Result<()> {
            self.up()?;
            // `stuck`: a finished copy cannot take its name
            if *self.stuck.lock().unwrap() && from.last().is_some_and(|n| n.ends_with("synofile-part")) {
                return Err(remote::errno(libc::EACCES));
            }
            let mut disk = self.disk.lock().unwrap();
            if disk.contains_key(to) {
                return Err(remote::errno(libc::EEXIST));
            }
            let data = disk.remove(from).ok_or_else(|| remote::errno(libc::ENOENT))?;
            disk.insert(to.to_vec(), data);
            Ok(())
        }
        fn remove(&self, path: &[String], _: bool) -> io::Result<()> {
            self.up()?;
            self.disk.lock().unwrap().remove(path).map(drop).ok_or_else(|| remote::errno(libc::ENOENT))
        }
        fn space(&self, _: &[String]) -> Option<(u64, u64)> {
            None
        }
        fn set_mtime(&self, _: &[String], _: i64) -> io::Result<()> {
            Ok(())
        }
        fn mode(&self, path: &[String]) -> io::Result<(u32, char)> {
            let e = self.stat(path)?;
            let kind = if e.name.starts_with("link") { 'l' } else { e.kind };
            Ok((self.modes.lock().unwrap().get(path).copied().unwrap_or(if e.is_dir() { 0o755 } else { 0o644 }), kind))
        }
        fn set_mode(&self, path: &[String], mode: u32) -> io::Result<()> {
            self.up()?;
            if path.last().is_some_and(|n| n.starts_with("root")) {
                return Err(remote::errno(libc::EACCES));
            }
            self.changes.lock().unwrap().push(format!("{} {mode:o}", path.join("/")));
            self.modes.lock().unwrap().insert(path.to_vec(), mode);
            Ok(())
        }
    }

    fn server(files: &[(&str, &str)]) -> Server {
        let s = Server::default();
        s.disk.lock().unwrap().extend(files.iter().map(|(p, d)| (p.split('/').map(String::from).collect(), d.as_bytes().to_vec())));
        s
    }

    /// A move of one file with "overwrite", between two connections to the server.
    fn moving(s: &Server, src: &str, dest: &str, renames: bool) -> (Engine, Step<()>) {
        let end = || End::Remote(Box::new(s.clone()));
        let ends = Ends { src: end(), dst: end(), renames: Cell::new(renames), gone: Cell::new(false) };
        let spec = serde_json::from_value(serde_json::json!({ "op": "move", "sources": [src], "dest": dest, "conflict": "overwrite" })).unwrap();
        let mut e = Engine::new(spec, Arc::new(super::super::Shared { state: Mutex::default(), wake: Condvar::new() }));
        let result = e.r_item(&ends, Path::new(src), None, Path::new(dest), "a.txt", true, false);
        (e, result)
    }

    fn perms(s: &Server, sources: &[&str], mask: u32, bits: u32, deep: bool) -> (Engine, Step<()>) {
        let spec = serde_json::from_value(serde_json::json!({ "op": "perms", "sources": sources, "mode": { "mask": mask, "bits": bits, "deep": deep } })).unwrap();
        let mut e = Engine::new(spec, Arc::new(super::super::Shared { state: Mutex::default(), wake: Condvar::new() }));
        let result = e.r_perms(&End::Remote(Box::new(s.clone())));
        (e, result)
    }

    #[test]
    fn permissions_change_only_where_touched() {
        let files = [("h/u/d/a.txt", ""), ("h/u/d/run.sh", ""), ("h/u/d/link.txt", ""), ("h/u/d/e/b.txt", "")];
        let s = server(&files);
        let at = |p: &str| p.split('/').map(String::from).collect::<Vec<_>>();
        s.modes.lock().unwrap().insert(at("h/u/d/run.sh"), 0o700);
        // the group writes and executes, all that is inside too: the text stays not executable
        let (e, r) = perms(&s, &["/:a/h/u/d"], 0o030, 0o030, true);
        assert!(r.is_ok());
        assert_eq!((e.p.errors, e.p.files_done, e.p.files_total), (0, 6, 6));
        assert_eq!(*s.changes.lock().unwrap(), ["h/u/d 775", "h/u/d/a.txt 664", "h/u/d/e 775", "h/u/d/e/b.txt 664", "h/u/d/run.sh 730"]);
        // as it is already: nothing is written; a link picked is left alone
        s.changes.lock().unwrap().clear();
        let (e, _) = perms(&s, &["/:a/h/u/d/a.txt", "/:a/h/u/d/link.txt"], 0o020, 0o020, false);
        assert!(s.changes.lock().unwrap().is_empty());
        assert_eq!((e.p.skipped, e.p.files_done), (1, 2));
    }

    #[test]
    fn a_folder_closes_after_what_is_in_it() {
        let s = server(&[("h/u/d/a.txt", ""), ("h/u/d/root.txt", "")]);
        let (e, r) = perms(&s, &["/:a/h/u/d"], 0o777, 0, true);
        assert!(r.is_ok());
        assert_eq!(*s.changes.lock().unwrap(), ["h/u/d/a.txt 0", "h/u/d 0"]);
        // one refused does not stop the others
        assert_eq!((e.p.errors, e.p.files_done, e.p.files_total), (1, 3, 3));
        *s.dead.lock().unwrap() = true;
        assert!(perms(&s, &["/:a/h/u/d"], 0o777, 0o755, true).1.is_err());
    }

    #[test]
    fn a_move_onto_itself_removes_nothing() {
        // the same path, then the same folder through another connection
        for (dest, errors) in [("/:a/share", 0), ("/:b/share", 1)] {
            let s = server(&[("share/a.txt", "only")]);
            let (e, result) = moving(&s, "/:a/share/a.txt", dest, false);
            assert!(result.is_ok());
            assert_eq!(e.p.errors, errors);
            assert_eq!(s.names(), ["share/a.txt=only"]);
        }
    }

    #[test]
    fn a_move_inside_a_server_renames_into_a_folder_already_there() {
        let s = server(&[("share/a.txt", "one"), ("share/d/b.txt", "two")]);
        let (e, result) = moving(&s, "/:a/share/a.txt", "/:a/share/d", true);
        assert!(result.is_ok());
        assert_eq!((e.p.errors, e.p.instant, e.p.bytes_free), (0, 1, 3));
        assert_eq!(s.names(), ["share/d/a.txt=one", "share/d/b.txt=two"]);
    }

    #[test]
    fn a_file_is_replaced_whole_or_not_at_all() {
        let files = [("share/a.txt", "new"), ("share/d/a.txt", "old")];
        let s = server(&files);
        assert!(moving(&s, "/:a/share/a.txt", "/:a/share/d", true).1.is_ok());
        assert_eq!(s.names(), ["share/d/a.txt=new"]);
        let s = server(&files);
        *s.stuck.lock().unwrap() = true;
        let (e, _) = moving(&s, "/:a/share/a.txt", "/:a/share/d", true);
        assert_eq!(e.p.errors, 1);
        assert_eq!(s.names(), ["share/a.txt=new", "share/d/a.txt=old"]);
    }

    #[test]
    fn an_original_changed_on_the_server_stays() {
        let s = server(&[("share/a.txt", "edit"), ("share/b.txt", "same")]);
        let end = || End::Remote(Box::new(s.clone()));
        let ends = Ends { src: end(), dst: end(), renames: Cell::new(false), gone: Cell::new(false) };
        let item = |name: &str| Leaving { src: Path::new("/:a/share").join(name), target: PathBuf::from("/x"), dir: false, seen: Seen { size: 4, mtime: 0 }, nsec: Some(0) };
        assert_eq!(r_leave(&ends, &item("a.txt")).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(r_leave(&ends, &item("b.txt")).is_ok());
        assert_eq!(s.names(), ["share/a.txt=edit"]);
        *s.dead.lock().unwrap() = true;
        assert!(r_leave(&ends, &item("a.txt")).is_err() && ends.gone.get());
    }

    #[test]
    fn a_server_gone_stops_the_job() {
        let s = server(&[("share/a.txt", "one")]);
        *s.dead.lock().unwrap() = true;
        let (e, result) = moving(&s, "/:a/share/a.txt", "/:a/share/d", true);
        assert!(result.is_err() && e.fatal.is_some());
        *s.dead.lock().unwrap() = false;
        // an answer about one item is not the server's end
        assert!(!End::Remote(Box::new(s)).gone(Path::new("/:a/share/x/y"), &io::Error::other("odd")));
    }
}
