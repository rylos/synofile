//! The process that moves the data. The daemon starts one per job, already
//! running as the user who asked, and reads its progress from stdout; the
//! commands (pause, cancel, an answer to a conflict) arrive on stdin.
//!
//! Copies go through a hidden temporary name beside the destination and
//! are renamed into place once complete, so an interrupted copy never
//! leaves a half file under the real name. On btrfs a copy is first tried
//! as a reflink clone, which shares the data and takes no time; moves are
//! renames whenever source and destination are the same subvolume.

use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::protocol::{Command, ConflictInfo, Event, FileState, Landed, Op, Pair, Policy, Progress, RecycleRoot, RowChange, Seen, Side, Spec, Status};
use super::partial::{self, BLOCK, Origin, Record, Sums};
use super::writeback::{self, Behind, Followed, wait_written};
use crate::fsops::{describe, rename_noreplace};

#[path = "remote_jobs.rs"]
mod remote_jobs;
#[path = "tree_jobs.rs"]
mod tree_jobs;

const EMIT_EVERY: Duration = Duration::from_millis(150);
const CHUNK: usize = 4 * 1024 * 1024;
/// Suffix of the hidden names copies are written under (see `part_name`).
const PART_TAG: &str = "synofile-part";
/// FICLONE, _IOW(0x94, 9, int): same as BTRFS_IOC_CLONE, in every kernel DSM ships.
const FICLONE: libc::c_ulong = 0x4004_9409;

/// The list of the files keeps this many; of the others only the number.
const MAX_ROWS: usize = 20_000;
/// How often the room left on the volume is looked at.
const ROOM_EVERY: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Control {
    paused: bool,
    cancel: bool,
    /// stopped because the daemon went away (a restart of the package), not by the user:
    /// the unfinished copies stay
    alone: bool,
    limit: u64,
    answer: Option<(u64, Policy, bool)>,
    limit_changed: bool,
    policy: Option<Policy>,
    /// rows of the list the user took out
    out: HashSet<u32>,
}

struct Shared {
    state: Mutex<Control>,
    wake: Condvar,
}

/// Stops the whole job; per-item failures are recorded and skipped.
struct Cancelled;

type Step<T> = Result<T, Cancelled>;

pub fn run() -> std::process::ExitCode {
    let stdin = io::stdin();
    let mut first = String::new();
    if stdin.lock().read_line(&mut first).is_err() {
        return std::process::ExitCode::FAILURE;
    }
    let spec: Spec = match serde_json::from_str(&first) {
        Ok(spec) => spec,
        Err(e) => {
            emit(&Event::Done { status: Status::Failed, msg: t!("richiesta non valida: {}", "invalid request: {}", e) });
            return std::process::ExitCode::FAILURE;
        }
    };
    crate::lang::set(&spec.lang);
    let shared = Arc::new(Shared { state: Mutex::new(Control { limit: spec.limit, ..Default::default() }), wake: Condvar::new() });
    let reader = Arc::clone(&shared);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(cmd) = serde_json::from_str::<Command>(&line) else { continue };
            let mut s = reader.state.lock().unwrap();
            match cmd {
                Command::Pause => s.paused = true,
                Command::Resume => s.paused = false,
                Command::Cancel => s.cancel = true,
                Command::Limit { bps } => {
                    s.limit = bps;
                    s.limit_changed = true;
                }
                Command::Answer { id, action, all } => s.answer = Some((id, action, all)),
                Command::Policy { policy } => s.policy = Some(policy),
                Command::Skip { i, skip } => {
                    if skip { s.out.insert(i) } else { s.out.remove(&i) };
                }
            }
            reader.wake.notify_all();
        }
        // the daemon went away: nobody can answer or watch, stop cleanly
        let mut s = reader.state.lock().unwrap();
        s.alone = !s.cancel;
        s.cancel = true;
        reader.wake.notify_all();
    });

    let mut engine = Engine::new(spec, shared);
    let (status, msg) = match engine.run() {
        Ok(()) => (Status::Ok, engine.summary()),
        Err(Cancelled) => {
            if engine.fatal.is_none() && !engine.alone() {
                engine.drop_kept();
            }
            // deepest first; remove_dir leaves any folder that holds something
            for dir in engine.made_dirs.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
            (Status::Cancelled, t!("annullato", "cancelled").to_string())
        }
    };
    // stopped by an error of the whole job, a server gone among them (`Engine::lost`)
    let status = if engine.fatal.is_some() { Status::Failed } else { status };
    let msg = engine.fatal.take().unwrap_or(msg);
    engine.emit_progress(true);
    emit(&Event::Done { status, msg });
    std::process::ExitCode::SUCCESS
}

fn emit(event: &Event) {
    let mut out = io::stdout().lock();
    let _ = serde_json::to_writer(&mut out, event);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// The files of a copy or a move, in the order they are copied, and what each
/// has come to. Changes are gathered and sent with the progress.
#[derive(Default)]
struct Files {
    paths: Vec<PathBuf>,
    index: HashMap<PathBuf, u32>,
    /// the row a folder's files start from: they follow one another
    dirs: HashMap<PathBuf, u32>,
    settled: Vec<bool>,
    more: u64,
    new: Vec<(String, u64)>,
    set: Vec<RowChange>,
}

impl Files {
    fn add(&mut self, path: &Path, name: String, size: u64) {
        // one met twice keeps its row
        if self.index.contains_key(path) {
            return;
        }
        if self.paths.len() >= MAX_ROWS {
            self.more += 1;
            return;
        }
        self.index.insert(path.to_path_buf(), self.paths.len() as u32);
        self.paths.push(path.to_path_buf());
        self.settled.push(false);
        self.new.push((name, size));
    }

    fn add_dir(&mut self, path: &Path) {
        if self.paths.len() < MAX_ROWS {
            self.dirs.insert(path.to_path_buf(), self.paths.len() as u32);
        }
    }

    fn set(&mut self, path: &Path, s: FileState, msg: &str) {
        let Some(&i) = self.index.get(path) else { return };
        self.settled[i as usize] = s != FileState::Running;
        self.set.push(RowChange { i, s, msg: msg.to_string(), to: String::new() });
    }

    /// The name a file got, when not its own.
    fn named(&mut self, path: &Path, s: FileState, to: &str) {
        let Some(&i) = self.index.get(path) else { return };
        self.set.push(RowChange { i, s, msg: String::new(), to: to.to_string() });
    }

    /// The files under a folder that have not had their turn.
    fn set_below(&mut self, dir: &Path, s: FileState, msg: &str) {
        let Some(&start) = self.dirs.get(dir) else { return };
        for i in start as usize..self.paths.len() {
            if !self.paths[i].starts_with(dir) {
                break;
            }
            if !self.settled[i] {
                self.settled[i] = true;
                self.set.push(RowChange { i: i as u32, s, msg: msg.to_string(), to: String::new() });
            }
        }
    }
}

/// The counters before an item, to tell afterwards what it has come to.
#[derive(Clone, Copy)]
struct Mark {
    errors: u64,
    skipped: u64,
    again: u64,
}

/// How a finished copy gets its name: over what is there (`rename_over`), or
/// never over anything (`rename_noreplace`).
type Place = fn(&Path, &Path) -> io::Result<()>;

fn rename_over(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/// How long the originals of a move to another disk wait for their copies to
/// be written down: one wait for the disk serves all the files of that time.
const LEAVE_AFTER: Duration = Duration::from_secs(5);
/// The same where that wait is long (a slow or busy disk).
const LEAVE_AFTER_MAX: Duration = Duration::from_secs(60);
/// At most this many copies are kept open until their data is written.
const MAX_OPEN: usize = 256;

/// An item a move copied, its original still there.
struct Leaving {
    src: PathBuf,
    target: PathBuf,
    dir: bool,
    /// size and date of the original when it was copied
    seen: Seen,
    /// the fraction of a second of its date (local: nanoseconds; on a server:
    /// tenths of a microsecond): one that changed since stays
    nsec: Option<i64>,
}

/// An original that is no longer what was copied.
fn changed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, t!("l'originale è cambiato durante lo spostamento: resta dov'è", "the original changed while it was being moved: it stays where it is"))
}

/// The original of `item`, on this NAS, goes.
fn leave(item: &Leaving) -> io::Result<()> {
    if item.dir {
        return fs::remove_dir(&item.src);
    }
    let now = match fs::symlink_metadata(&item.src) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        found => found?,
    };
    if item.nsec.is_some_and(|n| (item.seen.size, item.seen.mtime, n) != (now.len(), now.mtime(), now.mtime_nsec())) {
        return Err(changed());
    }
    fs::remove_file(&item.src)
}

/// Everything written where `items` went is on its disk, the names too.
fn sync_disks(items: &[Leaving]) -> io::Result<()> {
    let mut synced: Vec<u64> = Vec::new();
    let mut last = None;
    for item in items {
        let Some(dir) = item.target.parent() else { continue };
        if last == Some(dir) {
            continue;
        }
        last = Some(dir);
        let dev = fs::metadata(dir)?.dev();
        if synced.contains(&dev) {
            continue;
        }
        synced.push(dev);
        // a folder that can be written to but not read: through what was made there
        match File::open(dir).or_else(|_| File::open(&item.target)) {
            Ok(f) => {
                writeback::sync_all(&f)?;
            }
            // SAFETY: no arguments, no errors
            Err(_) => unsafe { libc::sync() },
        }
    }
    Ok(())
}

/// A finished copy, open to ask whether its data reached the disk.
fn open_copy(path: &Path) -> Option<File> {
    // never through a link, never waiting for a pipe
    let open = |o: &mut OpenOptions| o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok();
    open(OpenOptions::new().read(true)).or_else(|| open(OpenOptions::new().write(true))).filter(|f| f.metadata().is_ok_and(|m| m.is_file()))
}

/// Starts writing a finished copy to the disk without waiting: else the whole
/// load would begin only at `sync_disks`. Small files are left to the kernel.
fn start_writing(file: &File) {
    if file.metadata().is_ok_and(|m| m.len() >= 256 * 1024) {
        // SAFETY: an open descriptor; best effort, `sync_disks` reports the errors
        unsafe { libc::sync_file_range(file.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) };
    }
}

struct Engine {
    spec: Spec,
    shared: Arc<Shared>,
    p: Progress,
    last_emit: Instant,
    apply_all: Option<Policy>,
    conflicts: u64,
    /// folder the sources live in: progress names are relative to it
    base: PathBuf,
    window: (Instant, u64),
    buf: Vec<u8>,
    clone_works: Option<bool>,
    fatal: Option<String>,
    /// folders this job made: on cancel the ones left empty go
    made_dirs: Vec<PathBuf>,
    files: Files,
    /// items sent to the daemon as worth another try
    again: u64,
    last_error: String,
    /// what a move copied, the originals still there (`let_go`), and since when
    leaving: Vec<Leaving>,
    /// the copies among them not yet known to be on the disk, each with its
    /// original, and those that did not get there
    unwritten: Vec<(PathBuf, File)>,
    unwritten_bytes: u64,
    lost: HashMap<PathBuf, io::Error>,
    /// the destination is on a disk that gets pulled out, and what was
    /// finished there and may not be written yet (not of a move)
    removable: bool,
    /// its folder, and the number of the file system there when the job began
    home: Option<(PathBuf, u64)>,
    /// that disk in /sys: gone once it is pulled out
    node: Option<PathBuf>,
    /// the unfinished copy in hand can be found there after that (`blocks_written`)
    rooted: bool,
    ahead: writeback::Ahead,
    /// whether the item in hand gets names the destination takes, and those
    /// of the folders items were picked in
    adapt: bool,
    siblings: HashMap<PathBuf, HashMap<String, String>>,
    /// The names taken by items put beside one that was there (`Decision::Rename`).
    beside: HashMap<PathBuf, String>,
    leaving_since: Instant,
    leave_after: Duration,
    /// errors and second tries `let_go` found: not the item's in hand
    late: (u64, u64),
    /// files of a synchronization whose date the other side did not take
    undated: u64,
    /// the large copy in hand, and how many of its blocks the daemon knows
    live: Option<(PathBuf, usize)>,
    /// those that failed and can be taken up again
    kept: Vec<PathBuf>,
    /// the copy in hand is known to differ from its original
    wrong: bool,
    /// of the bytes to do, the holes of the files: a copy keeps them
    holes: u64,
    room_seen: Instant,
}

impl Engine {
    fn new(spec: Spec, shared: Arc<Shared>) -> Self {
        let base = spec.sources.first().and_then(|s| s.parent()).map(Path::to_path_buf).unwrap_or_default();
        Self {
            spec,
            shared,
            p: Progress::default(),
            last_emit: Instant::now() - EMIT_EVERY,
            apply_all: None,
            conflicts: 0,
            base,
            window: (Instant::now(), 0),
            buf: Vec::new(),
            clone_works: None,
            fatal: None,
            made_dirs: Vec::new(),
            files: Files::default(),
            again: 0,
            last_error: String::new(),
            leaving: Vec::new(),
            unwritten: Vec::new(),
            unwritten_bytes: 0,
            lost: HashMap::new(),
            removable: false,
            home: None,
            node: None,
            rooted: false,
            ahead: writeback::Ahead::default(),
            adapt: false,
            siblings: HashMap::new(),
            beside: HashMap::new(),
            leaving_since: Instant::now(),
            leave_after: LEAVE_AFTER,
            late: (0, 0),
            undated: 0,
            live: None,
            kept: Vec::new(),
            wrong: false,
            holes: 0,
            room_seen: Instant::now(),
        }
    }

    fn display(&self, path: &Path) -> String {
        path.strip_prefix(&self.base).unwrap_or(path).to_string_lossy().into_owned()
    }

    fn emit_progress(&mut self, force: bool) {
        if force || self.last_emit.elapsed() >= EMIT_EVERY {
            self.last_emit = Instant::now();
            if !self.files.new.is_empty() {
                emit(&Event::Files { rows: std::mem::take(&mut self.files.new), more: self.files.more });
            }
            if !self.files.set.is_empty() {
                emit(&Event::Rows { set: std::mem::take(&mut self.files.set) });
            }
            emit(&Event::Progress(self.p.clone()));
        }
    }

    fn error(&mut self, path: &Path, e: &io::Error) {
        self.error_msg(path, self.why(e));
    }

    /// Whether the disk was pulled out with the job at work: what it still has to write would
    /// go into the empty folder left where the disk was, on the volume of the system. Says so
    /// of `src`.
    pub(super) fn away(&mut self, src: &Path, target: &Path) -> bool {
        let Some((dir, dev)) = &self.home else { return false };
        if fs::metadata(dir).is_ok_and(|m| m.dev() == *dev) && self.node.as_ref().is_none_or(|n| n.exists()) {
            return false;
        }
        self.error(src, &io::Error::from_raw_os_error(libc::ENODEV));
        self.try_again(src, target, None);
        self.files.set(src, FileState::Failed, &self.last_error);
        true
    }

    /// `describe`, but a disk pulled out is called that, whatever error it gave.
    fn why(&self, e: &io::Error) -> String {
        if let Some(node) = &self.node
            && let Some(code @ (libc::EIO | libc::ENOENT | libc::EROFS | libc::ENODEV | libc::ENXIO)) = e.raw_os_error()
        {
            // the error can come a moment before the disk goes
            let until = Instant::now() + Duration::from_millis(if code == libc::EIO { 500 } else { 0 });
            loop {
                if !node.exists() {
                    return describe(&io::Error::from_raw_os_error(libc::ENODEV));
                }
                if Instant::now() >= until {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        describe(e)
    }

    fn error_msg(&mut self, path: &Path, msg: String) {
        self.p.errors += 1;
        self.last_error.clone_from(&msg);
        emit(&Event::Error { path: self.display(path), msg });
    }

    /// Tells the daemon of an item that can be tried again on its own.
    fn try_again(&mut self, src: &Path, dst: &Path, copied: Option<Seen>) {
        self.again += 1;
        // an extraction is tried again whole, never from its temporary folder
        if self.spec.op == Op::Extract {
            return;
        }
        // a name that is not UTF-8 cannot travel in the JSON
        if src.to_str().is_some() && dst.to_str().is_some() {
            emit(&Event::Again(Pair { src: src.to_path_buf(), dst: dst.to_path_buf(), copied }));
        }
    }

    /// A deletion that failed: the item picked is the one to try again.
    fn delete_failed(&mut self, path: &Path, last: &mut Option<PathBuf>) {
        let Some(top) = self.spec.sources.iter().find(|s| path.starts_with(s)).cloned() else { return };
        if last.as_ref() != Some(&top) {
            self.try_again(&top, &top, None);
            *last = Some(top);
        }
    }

    /// Before an item of a copy: true when the user took it out of the list.
    fn begin(&mut self, src: &Path) -> (Mark, bool) {
        let mark = Mark { errors: self.p.errors - self.late.0, skipped: self.p.skipped, again: self.again - self.late.1 };
        let Some(&i) = self.files.index.get(src) else { return (mark, false) };
        let out = self.shared.state.lock().unwrap().out.contains(&i);
        self.files.set(src, if out { FileState::Skipped } else { FileState::Running }, "");
        (mark, out)
    }

    /// Whether the user took out a file of this folder: it cannot be moved whole.
    fn some_out(&self, dir: &Path) -> bool {
        let s = self.shared.state.lock().unwrap();
        s.out.iter().any(|&i| self.files.paths.get(i as usize).is_some_and(|p| p.starts_with(dir)))
    }

    /// After an item: its state in the list, and whether it can be tried
    /// again. Of nested ones, the deepest that failed.
    fn settle(&mut self, src: &Path, dst: &Path, mark: Mark) -> FileState {
        let failed = self.p.errors - self.late.0 > mark.errors;
        let msg = if failed { self.last_error.clone() } else { String::new() };
        // one that failed is not among the skipped too
        if failed && self.files.index.contains_key(src) {
            self.p.skipped = mark.skipped;
        }
        let state = if failed {
            FileState::Failed
        } else if self.p.skipped > mark.skipped {
            FileState::Exists
        } else {
            FileState::Done
        };
        if failed && self.again - self.late.1 == mark.again {
            self.try_again(src, dst, None);
        }
        self.files.set(src, state, &msg);
        self.files.set_below(src, state, &msg);
        state
    }

    /// Whether what is copied from `src` to `dest` gets names that place takes.
    fn adapts(&self, src: &Path, dest: &Path) -> bool {
        crate::destname::refuses(dest, &self.spec.remotes) && !src.parent().is_some_and(|d| crate::destname::same_place(d, dest))
    }

    /// The name an item picked gets in `dest`. `list` tells what is in its
    /// folder: an item of it may have the adapted name already.
    fn top_name(&mut self, src: &Path, dest: &Path, list: impl FnOnce(&Path) -> Vec<String>) -> OsString {
        let own = src.file_name().unwrap_or_default().to_os_string();
        self.adapt = self.adapts(src, dest);
        // the names asked for (`Spec::into`; of a synchronization it is about its members)
        if self.spec.members.is_empty()
            && self.spec.into.len() == self.spec.sources.len()
            && let Some(i) = self.spec.sources.iter().position(|s| s == src)
        {
            return self.spec.into[i].clone().into();
        }
        let Some(name) = own.to_str().filter(|n| self.adapt && crate::destname::fit(n) != *n) else { return own };
        let dir = src.parent().unwrap_or(Path::new("/"));
        let all = self.siblings.entry(dir.to_path_buf()).or_insert_with(|| {
            let names = list(dir);
            crate::destname::fit_all(names.iter().map(String::as_str))
        });
        all.get(name).cloned().unwrap_or_else(|| crate::destname::fit(name).into_owned()).into()
    }

    /// Whether `name` is not the item's own but one the destination takes.
    fn renamed(&self, src: &Path, name: &OsStr) -> bool {
        self.adapt && src.file_name() != Some(name) && src.file_name().and_then(OsStr::to_str).is_some_and(|n| crate::destname::fit(n) != n)
    }

    /// `src` goes beside what has its name: for `note_name`, only of adapted names.
    fn put_beside(&mut self, src: &Path, target: &Path) {
        let adapted = self.adapt && src.file_name().and_then(OsStr::to_str).is_some_and(|n| crate::destname::fit(n) != n);
        if adapted && let Some(name) = target.file_name() {
            self.beside.insert(src.to_path_buf(), name.to_string_lossy().into_owned());
        }
    }

    /// An item has landed under an adapted name. `top`: it was picked, and
    /// whether that name was free.
    fn note_name(&mut self, src: &Path, to: &str, state: FileState, top: Option<bool>) {
        let beside = self.beside.remove(src);
        if state != FileState::Done {
            return;
        }
        // put beside what was there: that name was free, and it is the one it has
        let (to, top) = beside.as_deref().map_or((to, top), |other| (other, top.map(|_| true)));
        self.p.adapted += 1;
        self.files.named(src, state, to);
        if let (Some(fresh), Some(src), Op::Copy | Op::Move) = (top, src.file_name().and_then(OsStr::to_str), self.spec.op) {
            emit(&Event::Landed(Landed { src: src.to_string(), to: to.to_string(), fresh }));
        }
    }

    /// Keeps the original of `item` until its copy is surely on the disk.
    fn leave_later(&mut self, item: Leaving) {
        if self.leaving.is_empty() {
            self.leaving_since = Instant::now();
        }
        if let Some(f) = open_copy(&item.target) {
            self.unwritten_bytes += f.metadata().map_or(0, |m| m.len());
            self.unwritten.push((item.src.clone(), f));
        }
        self.leaving.push(item);
        if self.unwritten.len() >= MAX_OPEN || self.removable && self.unwritten_bytes > writeback::AHEAD_BYTES {
            self.flushing(true);
            self.write_down();
            self.flushing(false);
        }
    }

    /// Waits for the data of the copies still open; what fails is kept for
    /// `let_go`, by its original.
    fn write_down(&mut self) {
        let copies = std::mem::take(&mut self.unwritten);
        self.unwritten_bytes = 0;
        // all of them started first: the disk takes them in the order it likes
        for (_, f) in &copies {
            // SAFETY: an open descriptor; best effort, the wait reports the errors
            unsafe { libc::sync_file_range(f.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) };
        }
        for (src, f) in copies {
            if let Err(e) = wait_written(&f) {
                self.lost.insert(src, e);
            }
        }
    }

    fn leave_due(&self) -> bool {
        !self.leaving.is_empty() && self.leaving_since.elapsed() >= self.leave_after
    }

    /// The originals of what a move copied go, once the copies are on the
    /// disk: a power cut or a drive pulled out must not leave neither.
    /// `leave` removes one of them.
    fn let_go(&mut self, leave: &dyn Fn(&Leaving) -> io::Result<()>) {
        let items = std::mem::take(&mut self.leaving);
        if items.is_empty() {
            return;
        }
        let before = (self.p.errors, self.again);
        self.flushing(true);
        let started = Instant::now();
        self.write_down();
        let synced = sync_disks(&items);
        self.leave_after = (started.elapsed() * 4).clamp(LEAVE_AFTER, LEAVE_AFTER_MAX);
        self.flushing(false);
        for item in &items {
            let lost = self.lost.remove(&item.src);
            match lost.as_ref().map_or(synced.as_ref(), Err) {
                Ok(()) => self.left(item, leave(item)),
                // not surely there: every original stays
                Err(_) if item.dir => {}
                Err(e) => {
                    self.error(&item.src, e);
                    self.try_again(&item.src, &item.target, None);
                    self.files.set(&item.src, FileState::Failed, &self.last_error);
                }
            }
        }
        self.late.0 += self.p.errors - before.0;
        self.late.1 += self.again - before.1;
    }

    /// What became of the original of `item`.
    fn left(&mut self, item: &Leaving, result: io::Result<()>) {
        match result {
            // the folder moved: a cancel takes away only those made for what
            // was not copied, never the only one left
            Ok(()) if item.dir => self.made_dirs.retain(|d| *d != item.target),
            Ok(()) => {}
            // a skipped or failed child keeps the source folder: that is right
            Err(_) if item.dir => {}
            Err(e) => {
                if e.kind() == io::ErrorKind::InvalidData {
                    self.error(&item.src, &e);
                    self.try_again(&item.src, &item.target, None);
                } else {
                    self.error_msg(&item.src, t!("copiato, ma l'originale non si cancella: {}", "copied, but the original cannot be deleted: {}", describe(&e)));
                    self.try_again(&item.src, &item.target, Some(item.seen));
                }
                self.files.set(&item.src, FileState::Failed, &self.last_error);
            }
        }
    }

    /// Now and then during a copy: whether what is left still fits. Another
    /// program may be filling the volume.
    fn watch_room(&mut self) {
        if self.room_seen.elapsed() < ROOM_EVERY || self.p.method != "copy" || self.p.scanning {
            return;
        }
        self.room_seen = Instant::now();
        let Some(dest) = self.spec.dest.as_ref().filter(|d| !crate::remote::is_remote(d)) else { return };
        let left = self.p.bytes_total.saturating_sub(self.p.bytes_done);
        self.p.short = crate::fsops::space(dest).map(|(free, _)| (left, free)).filter(|(need, free)| need > free);
    }

    /// Between two chunks: honours pause, cancel and the speed limit, and
    /// reports progress now and then.
    fn checkpoint(&mut self) -> Step<()> {
        let mut paused_here = false;
        {
            let mut s = self.shared.state.lock().unwrap();
            loop {
                if s.cancel {
                    return Err(Cancelled);
                }
                if !s.paused {
                    break;
                }
                if !self.p.paused {
                    self.p.paused = true;
                    drop(s);
                    self.emit_progress(true);
                    s = self.shared.state.lock().unwrap();
                }
                paused_here = true;
                s = self.shared.wake.wait_timeout(s, Duration::from_millis(500)).unwrap().0;
            }
            if s.limit_changed {
                s.limit_changed = false;
                paused_here = true;
            }
        }
        if paused_here {
            self.p.paused = false;
            self.window = (Instant::now(), 0);
            self.emit_progress(true);
        }
        self.throttle()?;
        self.watch_room();
        self.emit_progress(false);
        Ok(())
    }

    fn throttle(&mut self) -> Step<()> {
        loop {
            let limit = self.shared.state.lock().unwrap().limit;
            if limit == 0 {
                return Ok(());
            }
            let due = Duration::from_secs_f64(self.window.1 as f64 / limit as f64);
            let elapsed = self.window.0.elapsed();
            if due <= elapsed {
                // a fresh window every few seconds keeps a change of limit quick to take effect
                if elapsed > Duration::from_secs(3) {
                    self.window = (Instant::now(), 0);
                }
                return Ok(());
            }
            std::thread::sleep((due - elapsed).min(Duration::from_millis(200)));
            if self.shared.state.lock().unwrap().cancel {
                return Err(Cancelled);
            }
            self.emit_progress(false);
        }
    }

    fn advance(&mut self, n: u64) {
        self.p.bytes_done += n;
        self.p.current_done += n;
        self.window.1 += n;
    }

    /// Bytes done without moving data: in the bar, not in the speed (nor in the limit's account).
    fn free(&mut self, n: u64) {
        self.p.bytes_done += n;
        self.p.bytes_free += n;
        self.p.current_done += n;
    }

    fn run(&mut self) -> Step<()> {
        let dest = self.spec.dest.clone().filter(|d| !matches!(self.spec.op, Op::Cleanup | Op::Compare | Op::Forget) && !crate::remote::is_remote(d));
        // what of it exists: a job makes the folders it lacks
        let there = dest.as_ref().and_then(|d| d.ancestors().find(|a| a.is_dir()));
        let disk = there.and_then(partial::disk_of);
        // with the disk away its folder may still be there, empty, on the volume of the system
        if self.spec.disk.is_some() && disk != self.spec.disk {
            self.fatal = Some(describe(&io::Error::from_raw_os_error(libc::ENODEV)));
            return Ok(());
        }
        let home = there.and_then(|d| Some((d.to_path_buf(), fs::metadata(d).ok()?.dev())));
        let Some(dest) = dest.filter(|d| super::queue::removable(d)) else { return self.work() };
        self.removable = true;
        // (none for file systems with no disk number of their own, as btrfs)
        self.node = home.as_ref().map(|(_, d)| PathBuf::from(format!("/sys/dev/block/{}:{}", libc::major(*d), libc::minor(*d)))).filter(|n| n.exists());
        self.home = home;
        if let Some(id) = disk {
            emit(&Event::Disk { id });
        }
        writeback::on_removable();
        // open before anything is written: a newer kernel tells it what failed since
        let held = File::open(&dest).ok();
        self.work()?;
        if self.fatal.is_some() { Ok(()) } else { self.written_out(held) }
    }

    /// `target` is complete: on a disk that gets pulled out it goes there now.
    fn finished(&mut self, src: &Path, target: &Path) {
        if self.removable
            && self.spec.op != Op::Move
            && let Some(file) = open_copy(target)
        {
            let lost = self.ahead.push(file, src, target);
            self.not_written(lost);
        }
    }

    /// Files counted as done that the disk did not take after all.
    fn not_written(&mut self, lost: Vec<writeback::Lost>) {
        for l in lost {
            if self.spec.op == Op::Compress {
                self.fatal = Some(self.why(&l.error));
                continue;
            }
            self.error(&l.src, &l.error);
            self.try_again(&l.src, &l.target, None);
            self.files.set(&l.src, FileState::Failed, &self.last_error);
        }
    }

    /// The end of a job on a disk that gets pulled out. The wait cannot be
    /// stopped, so it is a thread's: a cancel stops waiting for it.
    fn written_out(&mut self, held: Option<File>) -> Step<()> {
        self.p.step = "device".into();
        self.emit_progress(true);
        let mut ahead = std::mem::take(&mut self.ahead);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let lost = ahead.finish();
            let synced = match held {
                Some(f) => writeback::sync_all(&f),
                // a folder that can be written to but not read
                None => {
                    // SAFETY: no arguments, no errors
                    unsafe { libc::sync() };
                    Ok(())
                }
            };
            let _ = tx.send((lost, synced));
        });
        let (lost, synced) = loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(done) => break done,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => break (Vec::new(), Err(io::Error::other(e))),
            }
            if self.shared.state.lock().unwrap().cancel {
                return Err(Cancelled);
            }
            self.emit_progress(false);
        };
        self.p.step.clear();
        self.not_written(lost);
        if let Err(e) = synced {
            let why = self.why(&e);
            let gone = self.node.as_ref().is_some_and(|n| !n.exists());
            self.fatal = Some(if gone { why } else { t!("il disco non ha scritto tutto: {}", "the disk did not write everything: {}", why) });
        }
        Ok(())
    }

    fn work(&mut self) -> Step<()> {
        if self.spec.sources.iter().chain(&self.spec.dest).any(|p| crate::remote::is_remote(p)) {
            return self.remote_run();
        }
        match self.spec.op {
            Op::Delete => self.delete(),
            Op::Copy | Op::Move => self.transfer(),
            Op::Sync => self.sync(),
            Op::Compare => self.compare(),
            Op::Dates => self.dates(),
            Op::Compress => self.compress(),
            Op::Extract => self.extract(),
            Op::Perms => {
                self.fatal = Some(t!("i permessi si cambiano solo sui server SFTP", "permissions are changed on SFTP servers only"));
                Ok(())
            }
            Op::Cleanup => {
                self.cleanup();
                Ok(())
            }
            Op::Forget => {
                // some may be on a server, which its (empty) lists do not say
                self.forget();
                self.r_forget();
                Ok(())
            }
        }
    }

    /// The leftovers of a job the restart cut short: ".name.synofile-part"
    /// files and ".synofile-x-…" extraction folders, in the destination and
    /// in the trees it was copying into. Browser uploads abandoned there for
    /// a day go too. Nothing else is touched.
    fn cleanup(&mut self) {
        let Some(dest) = self.spec.dest.clone() else { return };
        // unfinished copies to go on with: not leftovers
        let keep: std::collections::HashSet<PathBuf> = self.spec.keep.iter().cloned().collect();
        let clean = |dir: &Path, deep: bool, stack: &mut Vec<PathBuf>, seen: &mut usize| {
            let Ok(items) = fs::read_dir(dir) else { return };
            for item in items.flatten() {
                *seen += 1;
                let name = item.file_name();
                let Ok(kind) = item.file_type() else { continue };
                if leftover(&name, &kind, || item.metadata().ok(), std::time::SystemTime::now()) && !(kind.is_file() && (in_use(&item.path()) || keep.contains(&item.path()))) && !extracting(&name) {
                    let _ = if kind.is_dir() { fs::remove_dir_all(item.path()) } else { fs::remove_file(item.path()) };
                } else if deep && kind.is_dir() {
                    stack.push(item.path());
                }
            }
        };
        let mut seen = 0usize;
        let mut stack = Vec::new();
        // the destination at its top level, the trees of the job's items in full
        clean(&dest, false, &mut stack, &mut seen);
        for src in self.spec.sources.clone() {
            if src.file_name().is_some() {
                stack.push(dest.join(self.top_name(&src, &dest, names_in)));
            }
            // an archive whose names the destination does not take was opened beside itself
            if self.spec.op == Op::Cleanup && self.adapt && let Some(dir) = src.parent() {
                clean(dir, false, &mut Vec::new(), &mut seen);
            }
        }
        // an extraction into a folder made for it: one of the names it could
        // get, known by what was left in it; gone too when nothing else is there
        if self.spec.into_folder {
            for name in self.spec.sources.iter().filter_map(|s| s.file_name()) {
                let name = name.to_string_lossy();
                for dir in names_tried(&dest, OsStr::new(&self.stem(&dest, &name)), "").take_while(|d| fs::symlink_metadata(d).is_ok()) {
                    if fs::read_dir(&dir).is_ok_and(|rd| rd.flatten().any(|e| e.file_name().as_bytes().starts_with(EXTRACT_TAG.as_bytes()))) {
                        clean(&dir, false, &mut stack, &mut seen);
                        let _ = fs::remove_dir(&dir);
                    }
                }
            }
        }
        // a synchronization wrote at the paths of its items, deep in dest
        // (the daemon keeps them only for a synchronization's cleanup)
        let members = if self.spec.into.is_empty() { &self.spec.members } else { &self.spec.into };
        let mut dirs: Vec<PathBuf> = members.iter().filter_map(|m| Path::new(m).parent().map(|p| dest.join(p))).collect();
        dirs.sort();
        dirs.dedup();
        for d in dirs {
            clean(&d, false, &mut stack, &mut seen);
        }
        // a second try wrote beside each of its items
        let mut dirs: Vec<PathBuf> = self.spec.pairs.iter().filter_map(|p| p.dst.parent().map(Path::to_path_buf)).collect();
        dirs.sort();
        dirs.dedup();
        for d in dirs {
            clean(&d, false, &mut stack, &mut seen);
        }
        stack.extend(self.spec.pairs.iter().map(|p| p.dst.clone()).filter(|p| p.is_dir()));
        // and the folders it was copying, in full
        stack.extend(members.iter().map(|m| dest.join(m)).filter(|p| p.is_dir()));
        while let Some(dir) = stack.pop() {
            if seen > 500_000 {
                return;
            }
            clean(&dir, true, &mut stack, &mut seen);
        }
    }

    fn summary(&self) -> String {
        let mut parts = vec![];
        if self.p.skipped > 0 {
            parts.push(t!("{} saltati", "{} skipped", self.p.skipped));
        }
        if self.p.errors > 0 {
            parts.push(t!("{} errori", "{} errors", self.p.errors));
        }
        if parts.is_empty() { t!("completato", "complete") } else { t!("completato: {}", "complete: {}", parts.join(", ")) }
    }

    // ---- copy and move ----

    fn transfer(&mut self) -> Step<()> {
        let Some(dest) = self.spec.dest.clone() else {
            self.fatal = Some(t!("manca la destinazione", "no destination"));
            return Ok(());
        };
        if !self.spec.pairs.is_empty() {
            return self.second_try(&dest);
        }
        let moving = self.spec.op == Op::Move;
        let sources = self.spec.sources.clone();

        if !self.can_write(&dest) {
            return Ok(());
        }
        // refuse a folder into itself before touching anything
        let dest_real = fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
        for src in &sources {
            let src_real = fs::canonicalize(src).unwrap_or_else(|_| src.clone());
            if fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) && dest_real.starts_with(&src_real) {
                self.fatal = Some(t!("non si può copiare o spostare «{}» dentro sé stessa", "“{}” cannot be copied or moved into itself", self.display(src)));
                return Ok(());
            }
        }

        // moves inside one subvolume are renames: no scan, no data
        let mut slow = Vec::new();
        if moving {
            self.p.phase = "move".into();
            self.p.method = "rename".into();
            self.p.files_total = sources.len() as u64;
            for src in sources {
                self.checkpoint()?;
                if src.file_name().is_none() {
                    continue;
                }
                let target = dest.join(self.top_name(&src, &dest, names_in));
                if src == target {
                    self.p.skipped += 1;
                    self.p.files_done += 1;
                    continue;
                }
                self.p.current = self.display(&src);
                match rename_noreplace(&src, &target) {
                    Ok(()) => {
                        self.p.files_done += 1;
                        self.p.instant += 1;
                        self.files.add(&src, self.display(&src), 0);
                        self.files.set(&src, FileState::Done, "");
                    }
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) || e.kind() == io::ErrorKind::AlreadyExists => {
                        slow.push(src)
                    }
                    Err(e) => {
                        self.error(&src, &e);
                        self.p.files_done += 1;
                        self.files.add(&src, self.display(&src), 0);
                        self.files.set(&src, FileState::Failed, &self.last_error);
                        self.try_again(&src, &target, None);
                    }
                }
            }
            if slow.is_empty() {
                return Ok(());
            }
            // what is left is counted again by the scan
            self.p.files_total = self.p.files_done;
        } else {
            slow = sources;
        }

        self.scan(&slow)?;
        if !self.room_for(&slow, &dest) {
            return Ok(());
        }
        self.p.phase = if moving { "move" } else { "copy" }.into();
        let result: Step<()> = slow.iter().filter(|s| s.file_name().is_some()).try_for_each(|src| {
            let name = self.top_name(src, &dest, names_in);
            self.item(src, &dest, &name, moving, true)
        });
        // after a cancel too: what was copied whole has moved
        self.let_go(&leave);
        result?;
        self.p.current.clear();
        self.p.current_size = 0;
        self.p.current_done = 0;
        Ok(())
    }

    /// What failed, again: each item to the place it was going to. A move
    /// then takes away the folders it leaves empty.
    fn second_try(&mut self, dest: &Path) -> Step<()> {
        let moving = self.spec.op == Op::Move;
        let (kept, pairs): (Vec<Pair>, Vec<Pair>) = self.spec.pairs.clone().into_iter().partition(|p| p.copied.is_some());
        let sources: Vec<PathBuf> = pairs.iter().map(|p| p.src.clone()).collect();
        self.scan(&sources)?;
        if !self.room_for(&sources, dest) {
            return Ok(());
        }
        self.p.files_total += kept.len() as u64;
        self.p.phase = if moving { "move" } else { "copy" }.into();
        let result: Step<()> = pairs.iter().try_for_each(|p| {
            let (Some(dir), Some(name)) = (p.dst.parent(), p.dst.file_name()) else { return Ok(()) };
            if let Err(e) = fs::create_dir_all(dir) {
                self.error(&p.src, &e);
                self.try_again(&p.src, &p.dst, None);
                self.files.set(&p.src, FileState::Failed, &self.last_error);
                self.files.set_below(&p.src, FileState::Failed, &self.last_error);
                match fs::symlink_metadata(&p.src) {
                    Ok(meta) if meta.is_dir() => self.skip_tree(&p.src),
                    Ok(meta) => self.skip(&meta),
                    Err(_) => {}
                }
                return Ok(());
            }
            let top = self.spec.roots.contains(&p.src);
            self.adapt = self.adapts(&p.src, dest);
            self.item(&p.src, dir, name, moving, top)
        });
        self.let_go(&leave);
        result?;
        for p in kept {
            self.checkpoint()?;
            self.p.current = self.display(&p.src);
            let sides = fs::symlink_metadata(&p.src).ok().zip(fs::symlink_metadata(&p.dst).ok());
            let same = sides.is_some_and(|(a, b)| {
                let as_copied = p.copied == Some(Seen { size: a.len(), mtime: a.mtime() });
                if a.file_type().is_symlink() {
                    return as_copied && b.file_type().is_symlink() && fs::read_link(&p.src).ok() == fs::read_link(&p.dst).ok();
                }
                as_copied && a.is_file() && b.is_file() && a.len() == b.len()
            });
            self.remove_kept(&p, same, |p| fs::remove_file(p));
        }
        if moving {
            self.empty_folders(|d| fs::remove_dir(d));
        }
        self.p.current.clear();
        self.p.current_size = 0;
        self.p.current_done = 0;
        Ok(())
    }

    /// The original of an item already copied: deleted when `same`, that is
    /// it has not changed since and the copy is still there, as big. The
    /// copy's date does not count: some disks round it.
    fn remove_kept(&mut self, p: &Pair, same: bool, remove: impl FnOnce(&Path) -> io::Result<()>) {
        self.p.files_done += 1;
        self.files.add(&p.src, self.display(&p.src), 0);
        let left = match same {
            true => match remove(&p.src) {
                Ok(()) => {
                    self.files.set(&p.src, FileState::Done, "");
                    return;
                }
                Err(e) => {
                    self.try_again(&p.src, &p.dst, p.copied);
                    t!("copiato, ma l'originale non si cancella: {}", "copied, but the original cannot be deleted: {}", describe(&e))
                }
            },
            false => t!("l'originale e la copia non sono più uguali: l'originale resta dov'è", "the original and the copy are no longer equal: the original stays where it is"),
        };
        self.error_msg(&p.src, left);
        self.files.set(&p.src, FileState::Failed, &self.last_error);
    }

    /// The folders a second try of a move leaves empty, up to the items
    /// first picked: `remove` fails on those that hold something.
    fn empty_folders(&mut self, remove: impl Fn(&Path) -> io::Result<()>) {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for p in &self.spec.pairs {
            for up in p.src.ancestors().skip(1) {
                if !self.spec.roots.iter().any(|r| up.starts_with(r)) {
                    break;
                }
                dirs.push(up.to_path_buf());
            }
        }
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        dirs.dedup();
        for d in dirs {
            let _ = remove(&d);
        }
    }

    /// Folder synchronization: each of `members`, a path under the source,
    /// copied to the same path under dest (its folders made as needed),
    /// replacing a file there. Nothing is deleted here: what the other side
    /// does not have goes to the recycle bin with a deletion job of its own.
    fn sync(&mut self) -> Step<()> {
        let (Some(dest), [root]) = (self.spec.dest.clone(), self.spec.sources.as_slice()) else {
            self.fatal = Some(t!("sincronizzazione non valida", "invalid synchronization"));
            return Ok(());
        };
        let root = root.clone();
        if !self.can_write(&dest) {
            return Ok(());
        }
        // plain relative paths only: nothing may lead out of either folder
        let plain = |p: &Path| !p.as_os_str().is_empty() && p.components().all(|c| matches!(c, std::path::Component::Normal(_)));
        let into = if self.spec.into.len() == self.spec.members.len() { &self.spec.into } else { &self.spec.members };
        let rels: Vec<(PathBuf, PathBuf)> =
            self.spec.members.iter().zip(into).map(|(m, to)| (PathBuf::from(m), PathBuf::from(to))).filter(|(m, to)| plain(m) && plain(to)).collect();
        self.adapt = crate::destname::refuses(&dest, &[]) && !crate::destname::same_place(&root, &dest);
        let sources: Vec<PathBuf> = rels.iter().map(|(r, _)| root.join(r)).collect();
        self.scan(&sources)?;
        if !self.room_for(&sources, &dest) {
            return Ok(());
        }
        self.p.phase = "copy".into();
        let expect: std::collections::HashMap<String, super::protocol::Expect> =
            self.spec.members.iter().cloned().zip(self.spec.expect.iter().copied()).collect();
        for (rel, to) in rels {
            let Some(name) = to.file_name().map(OsStr::to_os_string) else { continue };
            let src = root.join(&rel);
            let dest_dir = to.parent().map_or(dest.clone(), |p| dest.join(p));
            if !self.sync_ready(&src, &dest_dir.join(&name), expect.get(rel.to_str().unwrap_or_default()))? {
                self.files.set(&src, FileState::Failed, &self.last_error);
                self.files.set_below(&src, FileState::Failed, &self.last_error);
                match fs::symlink_metadata(&src) {
                    Ok(meta) if meta.is_dir() => self.skip_tree(&src),
                    Ok(meta) => self.skip(&meta),
                    Err(_) => {}
                }
                continue;
            }
            if let Err(e) = fs::create_dir_all(&dest_dir) {
                self.error(&dest_dir, &e);
                self.try_again(&src, &dest_dir.join(&name), None);
                self.files.set(&src, FileState::Failed, &self.last_error);
                self.files.set_below(&src, FileState::Failed, &self.last_error);
                match fs::symlink_metadata(&src) {
                    Ok(meta) if meta.is_dir() => self.skip_tree(&src),
                    Ok(meta) => self.skip(&meta),
                    Err(_) => {}
                }
                continue;
            }
            self.item(&src, &dest_dir, &name, false, false)?;
        }
        self.p.current.clear();
        self.p.current_size = 0;
        self.p.current_done = 0;
        Ok(())
    }

    /// Before a synchronized item is copied: both sides still as compared
    /// (else it is skipped: a file changed meanwhile is never copied over),
    /// and the file it replaces moved to the recycle bin first, when the
    /// destination's shared folder has one. False: skip the item.
    fn sync_ready(&mut self, src: &Path, target: &Path, expect: Option<&super::protocol::Expect>) -> Step<bool> {
        self.checkpoint()?;
        if self.away(src, target) {
            return Ok(false);
        }
        let changed = t!("cambiato dopo il confronto: saltato", "changed after the comparison: skipped");
        let seen = |m: &Metadata| super::protocol::Seen { size: if m.is_dir() { 0 } else { m.len() }, mtime: m.mtime() };
        let Ok(src_meta) = fs::symlink_metadata(src) else {
            self.error_msg(src, changed);
            return Ok(false);
        };
        let old = fs::symlink_metadata(target).ok();
        if let Some(e) = expect {
            let src_same = src_meta.is_dir() || e.src.is_none_or(|s| s == seen(&src_meta));
            let dst_same = match (&e.dst, &old) {
                (None, Some(_)) => false,
                (Some(d), Some(m)) => m.is_dir() || *d == seen(m),
                _ => true,
            };
            if !src_same || !dst_same {
                self.error_msg(src, changed);
                return Ok(false);
            }
        }
        let Some(old) = old else { return Ok(true) };
        if old.is_dir() || self.spec.recycle.is_empty() {
            // a folder is merged into; without a bin the file is replaced as asked
            return Ok(true);
        }
        Ok(self.old_to_bin(src, target))
    }

    /// Before a file is replaced: the old one into the recycle bin. False: it stays.
    fn old_to_bin(&mut self, src: &Path, target: &Path) -> bool {
        match recycle_target(&self.spec.recycle, target) {
            Bin::Recycle(root, rel) => match to_recycle(&root, &rel, target) {
                Ok(()) => true,
                Err(e) => {
                    self.error_msg(target, t!("non va nel Cestino, quindi non viene sostituito: {}", "it cannot go to the recycle bin, so it is not replaced: {}", e));
                    self.try_again(src, target, None);
                    false
                }
            },
            Bin::Permanent => true,
            Bin::Missing => {
                self.error_msg(target, t!("il Cestino di DSM non può prenderlo, quindi non viene sostituito", "DSM's recycle bin cannot take it, so it is not replaced"));
                false
            }
        }
    }

    fn scan(&mut self, sources: &[PathBuf]) -> Step<()> {
        self.p.phase = "scan".into();
        self.p.scanning = true;
        let listed = matches!(self.spec.op, Op::Copy | Op::Move | Op::Sync);
        let mut seen = 0u64;
        walk(sources, |path, meta| {
            seen += 1;
            if seen.is_multiple_of(512) {
                self.checkpoint()?;
            }
            if meta.is_dir() {
                self.p.dirs += 1;
                self.files.add_dir(path);
            } else {
                self.p.files_total += 1;
                let size = if meta.is_file() { meta.len() } else { 0 };
                self.p.bytes_total += size;
                self.holes += size.saturating_sub(meta.blocks().saturating_mul(512));
                if listed {
                    self.files.add(path, self.display(path), size);
                }
            }
            Ok(())
        })?;
        self.p.scanning = false;
        self.emit_progress(true);
        Ok(())
    }

    /// Fails the job at once when the user may not write into `dest`: else
    /// every item would fail on its own, after the whole scan.
    fn can_write(&mut self, dest: &Path) -> bool {
        if crate::fsops::access(dest, libc::W_OK | libc::X_OK) {
            return true;
        }
        let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dest.display().to_string());
        self.fatal = Some(t!("non hai il permesso di scrivere nella cartella «{}»", "you are not allowed to write to the folder “{}”", name));
        false
    }

    /// Fails the job early when the data cannot fit. A copy inside one
    /// btrfs mount may become clones that take no room, so it is let go.
    fn room_for(&mut self, sources: &[PathBuf], dest: &Path) -> bool {
        let Some((free, _)) = crate::fsops::space(dest) else { return true };
        // what an unfinished copy has is there already
        let free = free.saturating_add(self.already());
        if free >= self.p.bytes_total {
            return true;
        }
        // a move inside one file system renames, into folders already there too
        let dev = |p: &Path| fs::symlink_metadata(p).ok().map(|m| m.dev());
        if self.spec.op == Op::Move && dev(dest).is_some_and(|d| sources.iter().all(|s| dev(s) == Some(d))) {
            return true;
        }
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let target = mount_of(&mounts, dest);
        // holes take no room where the file system has them (an archive stores them as zeros)
        let keeps_holes = target.as_ref().is_some_and(|t| !matches!(t.1.as_str(), "vfat" | "msdos" | "exfat"));
        if self.spec.op != Op::Compress && keeps_holes && free >= self.p.bytes_total.saturating_sub(self.holes) {
            return true;
        }
        let all_clonable = sources.iter().all(|s| {
            let m = mount_of(&mounts, s);
            m.is_some() && m == target && target.as_ref().is_some_and(|t| t.1 == "btrfs")
        });
        if all_clonable && !self.spec.verify {
            return true;
        }
        self.fatal = Some(t!(
            "spazio insufficiente: servono {}, liberi {}",
            "not enough space: {} needed, {} free",
            human(self.p.bytes_total),
            human(free)
        ));
        false
    }

    /// One item of the tree: `src` lands in `dest_dir` as `name`.
    fn item(&mut self, src: &Path, dest_dir: &Path, name: &OsStr, moving: bool, top: bool) -> Step<()> {
        self.checkpoint()?;
        if self.away(src, &dest_dir.join(name)) {
            return Ok(());
        }
        if self.leave_due() {
            self.let_go(&leave);
        }
        let (mark, out) = self.begin(src);
        if out {
            if let Ok(meta) = fs::symlink_metadata(src) {
                self.skip(&meta);
            }
            return Ok(());
        }
        let renamed = self.renamed(src, name);
        let fresh = renamed && top && fs::symlink_metadata(dest_dir.join(name)).is_err();
        self.item_in(src, dest_dir, name, moving, top)?;
        let state = self.settle(src, &dest_dir.join(name), mark);
        if renamed {
            self.note_name(src, &name.to_string_lossy(), state, top.then_some(fresh));
        }
        Ok(())
    }

    fn item_in(&mut self, src: &Path, dest_dir: &Path, name: &OsStr, moving: bool, top: bool) -> Step<()> {
        let meta = match fs::symlink_metadata(src) {
            Ok(meta) => meta,
            Err(e) => {
                self.error(src, &e);
                return Ok(());
            }
        };
        let mut target = dest_dir.join(name);
        if top && !moving && target == src {
            // copy onto itself: keep both, the way every file manager does
            target = unique_name(dest_dir, name, &t!(" - Copia", " - Copy"));
        }
        self.p.current = self.display(src);
        self.p.current_size = if meta.is_file() { meta.len() } else { 0 };
        self.p.current_done = 0;

        let existing = fs::symlink_metadata(&target).ok();
        if meta.is_dir() {
            return self.dir(src, &meta, &target, existing, moving);
        }
        let mut replace = false;
        if let Some(old) = existing {
            // the answer may take hours: what moved so far is over with first
            if self.policy() == Policy::Ask {
                self.let_go(&leave);
            }
            match self.decide(src, &meta, &target, &old)? {
                Decision::Skip => {
                    self.skip(&meta);
                    return Ok(());
                }
                Decision::Rename(other) => {
                    self.put_beside(src, &other);
                    target = other;
                }
                Decision::Overwrite => {
                    if old.is_dir() {
                        self.error_msg(src, t!("al suo posto c'è una cartella con lo stesso nome", "a folder with the same name is in its place"));
                        self.skip(&meta);
                        return Ok(());
                    }
                    // the item itself, reached by another way (a folder mounted twice, a hard
                    // link): replaced and then removed as the original, nothing would be left
                    if moving && (old.dev(), old.ino()) == (meta.dev(), meta.ino()) {
                        self.skip(&meta);
                        return Ok(());
                    }
                    replace = true;
                }
            }
        }
        // nothing was there: what appeared meanwhile is not replaced
        let place: Place = if replace { rename_over } else { rename_noreplace };
        if moving {
            match place(src, &target) {
                Ok(()) => {
                    self.p.method = "rename".into();
                    self.p.instant += 1;
                    self.p.files_done += 1;
                    let n = if meta.is_file() { meta.len() } else { 0 };
                    self.free(n);
                    self.unverified(n);
                    return Ok(());
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                Err(e) => {
                    self.error(src, &e);
                    self.skip(&meta);
                    return Ok(());
                }
            }
        }
        let t = meta.file_type();
        let (done_before, verified_before, instant) = (self.p.bytes_done, self.p.verify_bytes, self.p.instant);
        let result = if t.is_file() {
            self.file(src, &meta, &target, place)
        } else if t.is_symlink() {
            fs::read_link(src).and_then(|link| {
                if !replace {
                    return std::os::unix::fs::symlink(link, &target);
                }
                // beside the file it replaces, which goes only once the link is
                // made: some file systems have no links
                let made = dest_dir.join(part_name(name));
                let _ = fs::remove_file(&made);
                std::os::unix::fs::symlink(link, &made).and_then(|()| fs::rename(&made, &target)).inspect_err(|_| {
                    let _ = fs::remove_file(&made);
                })
            })
        } else {
            Err(io::Error::other(t!("file speciale (dispositivo, socket o pipe): saltato", "special file (device, socket or pipe): skipped")))
        };
        match result {
            Ok(()) => {
                self.p.files_done += 1;
                self.finished(src, &target);
                if moving {
                    let seen = Seen { size: meta.len(), mtime: meta.mtime() };
                    let item = Leaving { src: src.to_path_buf(), target, dir: false, seen, nsec: Some(meta.mtime_nsec()) };
                    if self.p.instant > instant {
                        // cloned: one file system holds both, and writes the copy
                        // down with the removal or before it
                        let result = leave(&item);
                        self.left(&item, result);
                    } else {
                        self.leave_later(item);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(Cancelled),
            Err(e) => {
                self.error(src, &e);
                self.p.files_done += 1;
                if t.is_file() {
                    // the rest of a failed file counts as handled, so the time left stays true
                    let end = self.p.bytes_done.max(done_before + meta.len());
                    self.p.bytes_free += end - self.p.bytes_done;
                    self.p.bytes_done = end;
                    self.unverified(meta.len().saturating_sub(self.p.verify_bytes - verified_before));
                }
            }
        }
        Ok(())
    }

    fn skip(&mut self, meta: &Metadata) {
        self.p.skipped += 1;
        self.p.files_done += 1;
        if meta.is_file() {
            // skipped bytes count as handled, so the bar and the time left stay true
            self.p.bytes_done += meta.len();
            self.p.bytes_free += meta.len();
            self.unverified(meta.len());
        }
    }

    /// Bytes counted as done that the verification will not read back.
    fn unverified(&mut self, n: u64) {
        if self.spec.verify {
            self.p.verify_skip += n;
        }
    }

    fn dir(&mut self, src: &Path, meta: &Metadata, target: &Path, existing: Option<Metadata>, moving: bool) -> Step<()> {
        let mut target = target.to_path_buf();
        match existing {
            // the folder itself, reached by another way: it stays where it is
            Some(old) if moving && (old.dev(), old.ino()) == (meta.dev(), meta.ino()) => {
                self.skip_tree(src);
                return Ok(());
            }
            Some(old) if old.is_dir() => {} // merge into it
            Some(old) => match self.decide(src, meta, &target, &old)? {
                Decision::Skip => {
                    self.skip_tree(src);
                    return Ok(());
                }
                Decision::Rename(other) => {
                    self.put_beside(src, &other);
                    target = other;
                }
                Decision::Overwrite => {
                    if let Err(e) = fs::remove_file(&target) {
                        self.error(src, &e);
                        self.skip_tree(src);
                        return Ok(());
                    }
                }
            },
            None => {
                if moving && !self.some_out(src) {
                    match rename_noreplace(src, &target) {
                        Ok(()) => {
                            // the scan counted it: credit the whole tree at once
                            self.p.method = "rename".into();
                            self.credit_tree(&target);
                            return Ok(());
                        }
                        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                        Err(e) => {
                            self.error(src, &e);
                            self.skip_tree(src);
                            return Ok(());
                        }
                    }
                }
            }
        }
        let created = fs::symlink_metadata(&target).is_err();
        if created {
            if let Err(e) = fs::create_dir(&target) {
                self.error(src, &e);
                self.skip_tree(src);
                return Ok(());
            }
            self.made_dirs.push(target.clone());
        }
        let list = match fs::read_dir(src) {
            Ok(rd) => rd,
            Err(e) => {
                self.error(src, &e);
                return Ok(());
            }
        };
        let mut children: Vec<OsString> = Vec::new();
        for item in list {
            match item {
                Ok(item) => children.push(item.file_name()),
                // a list cut short (a bad disk): what it told is copied, and it is said
                Err(e) => {
                    self.error(src, &e);
                    break;
                }
            }
        }
        children.sort();
        let names = if self.adapt { crate::destname::fit_all(children.iter().filter_map(|c| c.to_str())) } else { HashMap::new() };
        for child in children {
            let name = child.to_str().and_then(|c| names.get(c)).map_or(child.as_os_str(), OsStr::new);
            self.item(&src.join(&child), &target, name, moving, false)?;
        }
        if created {
            if let (Ok(old), Ok(new)) = (File::open(src), File::open(&target)) {
                crate::fsops::copy_user_attrs(&old, &new);
            }
            set_times(&target, meta);
        }
        if moving {
            let item = Leaving { src: src.to_path_buf(), target, dir: true, seen: Seen { size: 0, mtime: meta.mtime() }, nsec: None };
            if self.leaving.is_empty() {
                let result = leave(&item);
                self.left(&item, result);
            } else {
                // after the files in it
                self.leaving.push(item);
            }
        }
        Ok(())
    }

    fn walk_counts(path: &Path) -> (u64, u64) {
        let (mut files, mut bytes) = (0, 0);
        let _ = walk::<()>(&[path.to_path_buf()], |_, m| {
            if !m.is_dir() {
                files += 1;
                if m.is_file() {
                    bytes += m.len();
                }
            }
            Ok(())
        });
        (files, bytes)
    }

    fn credit_tree(&mut self, path: &Path) {
        let (files, bytes) = Self::walk_counts(path);
        self.p.files_done += files;
        self.p.instant += files;
        self.p.bytes_done += bytes;
        self.p.bytes_free += bytes;
        self.unverified(bytes);
    }

    fn skip_tree(&mut self, path: &Path) {
        let (files, bytes) = Self::walk_counts(path);
        self.p.files_done += files;
        self.p.skipped += files;
        self.p.bytes_done += bytes;
        self.p.bytes_free += bytes;
        self.unverified(bytes);
    }

    /// What to do with a name already there: the last thing the user said.
    fn policy(&mut self) -> Policy {
        if let Some(p) = self.shared.state.lock().unwrap().policy.take() {
            self.apply_all = Some(p);
        }
        self.apply_all.unwrap_or(self.spec.conflict)
    }

    fn decide(&mut self, src: &Path, meta: &Metadata, target: &Path, old: &Metadata) -> Step<Decision> {
        let dir = target.parent().unwrap_or(Path::new("/"));
        let name = target.file_name().unwrap_or_default();
        let policy = match self.policy() {
            Policy::Ask => self.ask(src, meta, target, old)?,
            p => p,
        };
        Ok(match policy {
            Policy::Skip => Decision::Skip,
            Policy::Overwrite => Decision::Overwrite,
            Policy::Rename | Policy::Ask => Decision::Rename(unique_name(dir, name, "")),
            Policy::Newer => {
                if meta.mtime() > old.mtime() {
                    Decision::Overwrite
                } else {
                    Decision::Skip
                }
            }
        })
    }

    /// Asks the user through the daemon, and waits.
    fn ask(&mut self, src: &Path, meta: &Metadata, target: &Path, old: &Metadata) -> Step<Policy> {
        self.conflicts += 1;
        let id = self.conflicts;
        let dir = target.parent().unwrap_or(Path::new("/"));
        let name = target.file_name().unwrap_or_default();
        let info = ConflictInfo {
            id,
            name: name.to_string_lossy().into_owned(),
            path: self.display(src),
            source: Side { size: meta.len(), mtime: meta.mtime(), dir: meta.is_dir() },
            target: Side { size: old.len(), mtime: old.mtime(), dir: old.is_dir() },
            rename_to: unique_name(dir, name, "").file_name().unwrap_or_default().to_string_lossy().into_owned(),
        };
        self.ask_info(info)
    }

    /// Sends a conflict to the daemon and waits for the answer.
    fn ask_info(&mut self, info: ConflictInfo) -> Step<Policy> {
        let id = info.id;
        self.emit_progress(true);
        emit(&Event::Conflict(info));
        let mut s = self.shared.state.lock().unwrap();
        loop {
            if s.cancel {
                return Err(Cancelled);
            }
            if let Some((answer_id, action, all)) = s.answer.take()
                && answer_id == id {
                    drop(s);
                    if all {
                        self.apply_all = Some(action);
                    }
                    // the time spent waiting is not transfer time
                    self.window = (Instant::now(), 0);
                    return Ok(if action == Policy::Ask { Policy::Rename } else { action });
                }
            // a rule for all of them that was on its way while this was asked
            if let Some(p) = s.policy.filter(|p| *p != Policy::Ask) {
                s.policy = None;
                drop(s);
                self.apply_all = Some(p);
                self.window = (Instant::now(), 0);
                return Ok(p);
            }
            s = self.shared.wake.wait_timeout(s, Duration::from_millis(500)).unwrap().0;
        }
    }

    fn file(&mut self, src: &Path, meta: &Metadata, target: &Path, place: Place) -> io::Result<()> {
        let part = self.part_for(src, target);
        let input = File::open(src)?;
        // a leftover goes; the temporary file another live job holds (the same name copied
        // into the same folder at once) is that job's, never taken away
        if in_use(&part) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let origin = (meta.len() >= BLOCK).then(|| Origin::of(src, &input, meta));
        let (output, sums) = self.open_part(&part, origin.as_ref())?;
        let begun = !sums.is_empty();
        let result = self.fill(&input, &output, meta.len(), &part, origin.clone(), sums);
        if let Err(e) = result {
            drop(output);
            return Err(self.unfinished(e, || {
                let _ = fs::remove_file(&part);
            }));
        }
        // the blocks of before and those of now are to be of one and the same file
        let changed = begun && !input.metadata().is_ok_and(|m| origin == Some(Origin::of(src, &input, &m)));
        let result = if changed { Err(io::Error::other(t!("l'originale è cambiato durante la copia", "the original changed while it was copied"))) } else { Ok(()) };
        let result = result.and_then(|()| {
            crate::fsops::copy_user_attrs(&input, &output);
            set_file_times(&output, meta);
            if self.spec.op == Op::Move {
                start_writing(&output);
            }
            drop(output);
            place(&part, target)
        });
        if result.is_err() {
            let _ = fs::remove_file(&part);
        }
        self.whole();
        result
    }

    // ---- large copies cut short (`partial`) ----

    /// The temporary file of a copy. Not one that an unfinished copy of another file is
    /// waiting in: that one keeps its name, this gets the next.
    fn part_for(&self, src: &Path, target: &Path) -> PathBuf {
        let name = target.file_name().unwrap_or_default();
        let mut part = target.with_file_name(part_name(name));
        let mut n = 2;
        while self.spec.keep.contains(&part) && !self.spec.resume.iter().any(|r| r.part == part && r.origin.src == src) {
            part = target.with_file_name(crate::names::part_os(name, &format!("{n}.{PART_TAG}")));
            n += 1;
        }
        part
    }

    /// Bytes of this job already on their destination.
    fn already(&self) -> u64 {
        self.spec.resume.iter().map(|r| r.sums.len() as u64 * BLOCK).sum()
    }

    /// What can be gone on with for this copy: the original is as it was then.
    fn record(&self, part: &Path, origin: Option<&Origin>) -> Option<Record> {
        self.spec.resume.iter().find(|r| r.part == part && Some(&r.origin) == origin && !r.sums.is_empty()).cloned()
    }

    /// The temporary file open to be written: what an earlier job left, cut after its last
    /// good block, with the sums of these; or a new one.
    fn open_part(&mut self, part: &Path, origin: Option<&Origin>) -> io::Result<(File, Vec<String>)> {
        if let Some(record) = self.record(part, origin)
            && let Ok(file) = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(part)
        {
            // (or the job that had it ended just now, and the file is its finished copy)
            let same = |a: fs::Metadata, b: fs::Metadata| (a.dev(), a.ino()) == (b.dev(), b.ino());
            if !hold(&file) || !fs::symlink_metadata(part).is_ok_and(|p| file.metadata().is_ok_and(|f| same(p, f))) {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            let sums = self.good_blocks(&file, &record)?;
            if !sums.is_empty() {
                let at = sums.len() as u64 * BLOCK;
                file.set_len(at)?;
                (&file).seek(io::SeekFrom::Start(at))?;
                return Ok((file, sums));
            }
        }
        let _ = fs::remove_file(part);
        let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o666).open(part)?;
        hold(&file);
        Ok((file, Vec::new()))
    }

    /// The blocks from the start of an unfinished copy that are on the disk as they were
    /// written. An error only when the job is cancelled.
    fn good_blocks(&mut self, file: &File, record: &Record) -> io::Result<Vec<String>> {
        let Ok(meta) = file.metadata() else { return Ok(Vec::new()) };
        let there = (meta.len() / BLOCK).min(record.sums.len() as u64);
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > record.origin.size || there == 0 {
            return Ok(Vec::new());
        }
        self.p.step = "resume".into();
        self.emit_progress(true);
        let good = if partial::from_disk(file, meta.len()) { self.count_good(file, &record.sums[..there as usize]) } else { Ok(0) };
        self.p.step.clear();
        let mut sums = record.sums.clone();
        sums.truncate(good?);
        Ok(sums)
    }

    fn count_good(&mut self, mut file: &File, want: &[String]) -> io::Result<usize> {
        self.buf.resize(CHUNK, 0);
        // a file with holes reads them as zeros without asking the disk
        if file.seek(io::SeekFrom::Start(0)).is_err() {
            return Ok(0);
        }
        for (i, want) in want.iter().enumerate() {
            let mut sums = Sums::default();
            let mut left = BLOCK;
            while left > 0 {
                let most = left.min(CHUNK as u64) as usize;
                // a block the disk cannot give back is not a good one
                let Ok(n @ 1..) = file.read(&mut self.buf[..most]) else { return Ok(i) };
                sums.add(&self.buf[..n]);
                left -= n as u64;
                self.stop()?;
            }
            if sums.list.first() != Some(want) {
                return Ok(i);
            }
            self.free(BLOCK);
        }
        Ok(want.len())
    }

    /// A checkpoint inside the copy of a file.
    fn stop(&mut self) -> io::Result<()> {
        self.checkpoint().map_err(|_| io::Error::from(io::ErrorKind::Interrupted))
    }

    /// From here on the copy can be taken up again.
    fn resumable(&mut self, part: &Path, origin: Origin, disk: Option<String>, sums: &[String]) {
        // names that are not UTF-8 cannot travel in the JSON
        if part.to_str().is_none() || origin.src.to_str().is_none() {
            return;
        }
        self.live = Some((part.to_path_buf(), sums.len()));
        self.rooted = false;
        emit(&Event::Partial(Record { part: part.to_path_buf(), origin, disk, sums: sums.to_vec() }));
    }

    /// The blocks summed up since the last time are written; `local`: the file here they are in.
    fn blocks_written(&mut self, sums: &Sums, local: Option<&File>) -> io::Result<()> {
        let Some((part, told)) = &mut self.live else { return Ok(()) };
        if *told == sums.list.len() {
            return Ok(());
        }
        // a disk pulled out keeps only what it was told to, the length of the file too
        if self.removable
            && let Some(file) = local
        {
            if !self.rooted {
                // the folders made for it too, which the sync of a file leaves out
                // SAFETY: an open descriptor; what it cannot write, the next line says
                unsafe { libc::syncfs(file.as_raw_fd()) };
            }
            file.sync_data()?;
            self.rooted = true;
        }
        for sum in &sums.list[*told..] {
            emit(&Event::Block { part: part.clone(), sum: sum.clone() });
        }
        *told = sums.list.len();
        Ok(())
    }

    /// The copy in hand is not one to go on with (any more).
    fn whole(&mut self) {
        if let Some((part, _)) = self.live.take() {
            emit(&Event::Whole { part });
        }
    }

    /// A copy that stopped: what is there stays, to go on from, unless the user wanted it
    /// stopped, it is known to be wrong or it has no whole block.
    fn unfinished(&mut self, e: io::Error, remove: impl FnOnce()) -> io::Error {
        let wrong = std::mem::take(&mut self.wrong);
        if (e.kind() != io::ErrorKind::Interrupted || self.alone()) && !wrong && self.live.as_ref().is_some_and(|l| l.1 > 0) {
            self.kept.extend(self.live.take().map(|l| l.0));
        } else {
            remove();
            self.whole();
        }
        e
    }

    fn alone(&self) -> bool {
        self.shared.state.lock().unwrap().alone
    }

    /// Cancelled: nor do the copies that failed before stay.
    fn drop_kept(&mut self) {
        for part in std::mem::take(&mut self.kept) {
            if crate::remote::is_remote(&part) {
                // its server may be gone: the daemon sees to it
                continue;
            }
            if fs::remove_file(&part).is_ok() {
                emit(&Event::Whole { part });
            }
        }
    }

    /// Copies a large file block by block, so that it can be taken up again; `sums` are the
    /// blocks there already.
    fn fill_blocks(&mut self, mut input: &File, mut output: &File, size: u64, part: &Path, origin: Origin, sums: Vec<String>) -> io::Result<()> {
        self.buf.resize(CHUNK, 0);
        if partial::rereads(output) {
            let disk = part.parent().and_then(partial::disk_of);
            self.resumable(part, origin, disk, &sums);
        }
        let mut sums = Sums::after(sums);
        let mut at = sums.list.len() as u64 * BLOCK;
        input.seek(io::SeekFrom::Start(at))?;
        // a file with holes keeps them (a virtual machine's disk): only its data is copied
        let sparse = input.metadata().is_ok_and(|m| has_holes(&m));
        let mut data_end = if sparse { at } else { size };
        let mut behind = Behind::new();
        behind.hole(output, at)?;
        while at < size {
            if at >= data_end {
                let (start, end) = next_data(input, at, size)?;
                output.seek(io::SeekFrom::Start(start))?;
                // its length tells how far it got
                output.set_len(start)?;
                behind.hole(output, start - at)?;
                sums.zeros(start - at);
                self.blocks_written(&sums, Some(output))?;
                self.free(start - at);
                (at, data_end) = (start, end);
                self.stop()?;
                continue;
            }
            let want = (data_end - at).min(CHUNK as u64) as usize;
            let n = match input.read(&mut self.buf[..want]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                n => n?,
            };
            if n == 0 {
                // the file shrank while we copied it
                break;
            }
            output.write_all(&self.buf[..n])?;
            behind.wrote(output, n as u64)?;
            sums.add(&self.buf[..n]);
            self.blocks_written(&sums, Some(output))?;
            at += n as u64;
            self.advance(n as u64);
            self.stop()?;
        }
        if !self.spec.verify {
            return Ok(());
        }
        self.flushing(true);
        let synced = output.sync_data();
        self.flushing(false);
        synced?;
        // SAFETY: drop the copy from the page cache, so the check reads the disk
        unsafe { libc::posix_fadvise(output.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        let mut back = File::open(part)?;
        self.read_back(&mut back, size, &sums.finish())
    }

    /// Reads a copy back from where it landed and compares its blocks.
    fn read_back(&mut self, back: &mut dyn Read, size: u64, want: &[String]) -> io::Result<()> {
        let phase = std::mem::replace(&mut self.p.phase, "verify".into());
        self.p.current_done = 0;
        self.p.current_size = size;
        let mut check = Sums::default();
        loop {
            let n = back.read(&mut self.buf)?;
            if n == 0 {
                break;
            }
            check.add(&self.buf[..n]);
            self.p.verify_bytes += n as u64;
            self.p.current_done += n as u64;
            self.stop()?;
        }
        self.p.phase = phase;
        if check.finish() != want {
            self.wrong = true;
            return Err(io::Error::other(t!("verifica fallita: la copia è diversa dall'originale", "verification failed: the copy differs from the original")));
        }
        Ok(())
    }

    /// The unfinished copies of `Spec::resume` go. Of one that is not there, only when its
    /// disk is: the daemon keeps the others for when that comes back.
    fn forget(&mut self) {
        for r in self.spec.resume.clone() {
            let ours = r.part.file_name().is_some_and(|n| n.as_bytes().starts_with(b".") && n.as_bytes().ends_with(PART_TAG.as_bytes()));
            if ours && !crate::remote::is_remote(&r.part) {
                let here = r.disk.is_some() && r.part.parent().and_then(partial::disk_of) == r.disk;
                let gone = match fs::symlink_metadata(&r.part) {
                    Ok(m) => m.is_file() && (here || r.disk.is_none()) && !in_use(&r.part) && fs::remove_file(&r.part).is_ok(),
                    Err(e) => here && e.kind() == io::ErrorKind::NotFound,
                };
                if gone {
                    emit(&Event::Whole { part: r.part });
                }
            }
        }
    }

    fn fill(&mut self, input: &File, mut output: &File, size: u64, part: &Path, origin: Option<Origin>, sums: Vec<String>) -> io::Result<()> {
        if self.clone_works != Some(false) && !self.spec.verify && sums.is_empty() {
            // SAFETY: two open descriptors
            let rc = unsafe { libc::ioctl(output.as_raw_fd(), FICLONE as _, input.as_raw_fd()) };
            if rc == 0 {
                self.clone_works = Some(true);
                self.p.method = "clone".into();
                self.p.instant += 1;
                self.free(size);
                return Ok(());
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(err @ (libc::EXDEV | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOTTY | libc::EPERM)) => {
                    // other volume, or a filesystem without reflinks: stream the bytes. EINVAL
                    // is about this file alone (one without checksums on btrfs)
                    if self.clone_works.is_none() && err != libc::EINVAL {
                        self.clone_works = Some(false);
                    }
                }
                _ => return Err(e),
            }
        }
        // SAFETY: an open descriptor; advice only
        unsafe { libc::posix_fadvise(input.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
        self.p.method = "copy".into();
        if let Some(origin) = origin {
            return self.fill_blocks(input, output, size, part, origin, sums);
        }
        if self.spec.verify {
            return self.fill_verified(input, output, size, part);
        }
        let mut left = size;
        // a file with holes keeps them (a virtual machine's disk): only its data is copied
        let sparse = input.metadata().is_ok_and(|m| has_holes(&m));
        let mut data_end = if sparse { 0 } else { size };
        let mut sent = false;
        let mut behind = Behind::new();
        while left > 0 {
            let at = size - left;
            if at >= data_end {
                let (start, end) = next_data(input, at, size)?;
                output.seek(io::SeekFrom::Start(start))?;
                behind.hole(output, start - at)?;
                self.free(start - at);
                left = size - start;
                data_end = end;
                continue;
            }
            let want = (data_end - at).min(CHUNK as u64) as usize;
            // SAFETY: two open descriptors, offset taken from the input
            let n = unsafe { libc::sendfile(output.as_raw_fd(), input.as_raw_fd(), std::ptr::null_mut(), want) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOSYS)) && !sent {
                    return self.fill_plain(input, output, size);
                }
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                // the file shrank while we copied it
                break;
            }
            sent = true;
            left -= n as u64;
            behind.wrote(output, n as u64)?;
            self.advance(n as u64);
            if self.checkpoint().is_err() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
        if sparse && left == 0 {
            // the hole at its end
            output.set_len(size)?;
        }
        Ok(())
    }

    fn fill_plain(&mut self, mut input: &File, mut output: &File, _size: u64) -> io::Result<()> {
        if self.buf.len() != CHUNK {
            self.buf = vec![0; CHUNK];
        }
        let mut behind = Behind::new();
        loop {
            let n = input.read(&mut self.buf)?;
            if n == 0 {
                return Ok(());
            }
            output.write_all(&self.buf[..n])?;
            behind.wrote(output, n as u64)?;
            self.advance(n as u64);
            if self.checkpoint().is_err() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
    }

    /// Around the wait for the last writes, which moves no data to count.
    fn flushing(&mut self, on: bool) {
        self.p.step = if on { "flush".into() } else { String::new() };
        self.emit_progress(on);
    }

    /// Copies while hashing, then reads the copy back and compares.
    fn fill_verified(&mut self, mut input: &File, mut output: &File, size: u64, part: &Path) -> io::Result<()> {
        if self.buf.len() != CHUNK {
            self.buf = vec![0; CHUNK];
        }
        let mut hash = xxhash_rust::xxh3::Xxh3::new();
        // holes are read as the zeros they are, checked like the rest, and not written
        let sparse = input.metadata().is_ok_and(|m| has_holes(&m));
        let mut behind = Behind::new();
        loop {
            let n = input.read(&mut self.buf)?;
            if n == 0 {
                break;
            }
            hash.update(&self.buf[..n]);
            if sparse {
                for piece in self.buf[..n].chunks(ZEROS.len()) {
                    if *piece == ZEROS[..piece.len()] {
                        output.seek(io::SeekFrom::Current(piece.len() as i64))?;
                    } else {
                        output.write_all(piece)?;
                    }
                }
            } else {
                output.write_all(&self.buf[..n])?;
            }
            behind.wrote(output, n as u64)?;
            self.advance(n as u64);
            if self.checkpoint().is_err() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
        if sparse {
            // the hole at its end
            let end = output.stream_position()?;
            output.set_len(end)?;
        }
        self.flushing(true);
        let synced = output.sync_data();
        self.flushing(false);
        synced?;
        // SAFETY: drop the copy from the page cache, so the check reads the disk
        unsafe { libc::posix_fadvise(output.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        let phase = std::mem::replace(&mut self.p.phase, "verify".into());
        self.p.current_done = 0;
        self.p.current_size = size;
        let mut check = xxhash_rust::xxh3::Xxh3::new();
        let mut back = File::open(part)?;
        loop {
            let n = back.read(&mut self.buf)?;
            if n == 0 {
                break;
            }
            check.update(&self.buf[..n]);
            self.p.verify_bytes += n as u64;
            self.p.current_done += n as u64;
            if self.checkpoint().is_err() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
        self.p.phase = phase;
        if check.digest128() != hash.digest128() {
            return Err(io::Error::other(t!("verifica fallita: la copia è diversa dall'originale", "verification failed: the copy differs from the original")));
        }
        Ok(())
    }

    // ---- archives ----

    fn compress(&mut self) -> Step<()> {
        let Some(dest) = self.spec.dest.clone() else {
            self.fatal = Some(t!("manca la destinazione", "no destination"));
            return Ok(());
        };
        let sources = self.spec.sources.clone();
        let level = self.spec.level.clone().unwrap_or_else(|| "normal".into());
        let mut name = self.spec.name.clone().unwrap_or_else(|| t!("Archivio.zip", "Archive.zip"));
        let format = crate::pack::Format::of(&name).unwrap_or_else(|| {
            name.push_str(".zip");
            crate::pack::Format::Zip
        });
        if crate::destname::refuses(&dest, &[]) {
            name = crate::destname::fit(&name).into_owned();
        }
        if !self.can_write(&dest) {
            return Ok(());
        }
        self.scan(&sources)?;
        if !self.room_for(&[], &dest) {
            return Ok(());
        }
        self.p.phase = "compress".into();
        self.p.method = format.method(&level).into();
        let mut target = dest.join(&name);
        if fs::symlink_metadata(&target).is_ok() {
            target = unique_name(&dest, OsStr::new(&name), "");
        }
        let part = dest.join(part_name(target.file_name().unwrap_or_default()));
        // a leftover of an archive cut short goes, another live job's does not
        if in_use(&part) {
            self.fatal = Some(describe(&io::Error::from_raw_os_error(libc::EBUSY)));
            return Ok(());
        }
        let _ = fs::remove_file(&part);
        let file = match OpenOptions::new().write(true).create_new(true).mode(0o666).open(&part) {
            Ok(f) => {
                hold(&f);
                f
            }
            Err(e) => {
                self.fatal = Some(describe(&e));
                return Ok(());
            }
        };
        let result = crate::pack::Writer::new(Followed(file, Behind::new()), format, &level).and_then(|mut out| {
            self.pack_sources(&mut out, &sources, &target)?;
            out.finish(&mut |step| self.packed(step)).map(drop)
        });
        match result {
            Ok(()) => {
                let mut placed = rename_noreplace(&part, &target);
                if placed.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::EEXIST)) {
                    // the name was taken while it was being made
                    target = unique_name(&dest, OsStr::new(&name), "");
                    placed = rename_noreplace(&part, &target);
                }
                if placed.is_ok() {
                    self.finished(&target, &target);
                }
                if let Err(e) = placed {
                    let _ = fs::remove_file(&part);
                    self.fatal = Some(describe(&e));
                }
                self.p.current.clear();
                Ok(())
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                if e.kind() == io::ErrorKind::Interrupted {
                    return Err(Cancelled);
                }
                self.fatal = Some(describe(&e));
                Ok(())
            }
        }
    }

    /// What an archive's writer says of its work. The item it reads can be one added a
    /// while ago: a 7z takes them many at a time.
    fn packed(&mut self, step: crate::pack::Step) -> io::Result<()> {
        match step {
            crate::pack::Step::Read(name, size, n) => {
                if self.p.current != name {
                    self.p.current = name.to_string();
                    self.p.current_size = size;
                    self.p.current_done = 0;
                }
                self.advance(n);
            }
            crate::pack::Step::Done => self.p.files_done += 1,
        }
        self.stop()
    }

    fn pack_sources<W: Write + Seek>(&mut self, out: &mut crate::pack::Writer<W>, sources: &[PathBuf], target: &Path) -> io::Result<()> {
        let mut stack: Vec<PathBuf> = sources.iter().rev().cloned().collect();
        while let Some(path) = stack.pop() {
            if path == target {
                continue;
            }
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                // left out: said, not dropped
                Err(e) => {
                    self.error(&path, &e);
                    continue;
                }
            };
            let name = self.display(&path);
            self.p.current = name.clone();
            self.p.current_size = if meta.is_file() { meta.len() } else { 0 };
            self.p.current_done = 0;
            if meta.is_dir() {
                out.add_dir(&name, &meta)?;
                let list = match fs::read_dir(&path) {
                    Ok(rd) => rd,
                    Err(e) => {
                        self.error(&path, &e);
                        continue;
                    }
                };
                let mut children: Vec<PathBuf> = Vec::new();
                for item in list {
                    match item {
                        Ok(e) if crate::fsops::is_system_name(&e.file_name().to_string_lossy()) => {}
                        Ok(e) => children.push(e.path()),
                        Err(e) => {
                            self.error(&path, &e);
                            break;
                        }
                    }
                }
                children.sort();
                stack.extend(children.into_iter().rev());
            } else if meta.is_file() {
                let file = match File::open(&path) {
                    Ok(f) => f,
                    Err(e) => {
                        self.error(&path, &e);
                        self.skip(&meta);
                        continue;
                    }
                };
                // SAFETY: an open descriptor; advice only
                unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
                if out.add_file(&name, &meta, &path, file, &mut |step| self.packed(step))? {
                    self.error_msg(&path, t!("si è accorciato mentre veniva letto: nell'archivio finisce con degli zeri", "it got shorter while it was read: in the archive it ends with zeros"));
                }
            } else if meta.file_type().is_symlink() {
                let link = fs::read_link(&path).unwrap_or_default();
                out.add_symlink(&name, &meta, &link, &mut |step| self.packed(step))?;
            } else {
                self.p.files_done += 1;
            }
        }
        Ok(())
    }

    fn extract(&mut self) -> Step<()> {
        let (Some(archive), Some(dest)) = (self.spec.sources.first().cloned(), self.spec.dest.clone()) else {
            self.fatal = Some(t!("manca la destinazione", "no destination"));
            return Ok(());
        };
        if !self.can_write(&dest) {
            return Ok(());
        }
        let size = fs::metadata(&archive).map(|m| m.len()).unwrap_or(0);
        self.p.phase = "extract".into();
        self.p.bytes_total = size;
        self.p.files_total = 0;
        let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let tool = Tool::of(crate::archive::format(&name));
        self.p.method = if tool == Tool::Unrar { "unrar" } else { "7z" }.into();
        // names the destination does not take would stop the tool: opened beside the archive
        // then, and copied from there
        let fits = || crate::archive::members(&archive).is_ok_and(|all| all.iter().all(|m| m.path.split('/').all(|n| crate::destname::fit(n) == n)));
        let stage = if crate::destname::refuses(&dest, &[]) && !fits() {
            let beside = archive.parent().filter(|d| !crate::destname::refuses(d, &[]));
            if beside.is_none() {
                self.fatal = Some(t!("l'archivio contiene nomi che questo disco non accetta: copialo prima in una cartella del NAS", "the archive holds names this disk does not take: copy it to a folder of the NAS first"));
                return Ok(());
            }
            beside
        } else {
            None
        };
        let work = match Unpack::prepare(&dest, &self.stem(&dest, &name), self.spec.into_folder, stage) {
            Ok(work) => work,
            Err(e) => {
                self.fatal = Some(describe(&e));
                return Ok(());
            }
        };
        let list = match self.extract_list(&archive, &work) {
            Ok(list) => list,
            Err(msg) => {
                work.discard();
                self.fatal = Some(msg);
                return Ok(());
            }
        };
        let password = self.spec.password.clone().unwrap_or_default();
        let cmd = tool_command(tool, &archive, &work.tmp, list.as_deref(), password.is_empty());
        let (code, out) = match self.run_tool(cmd, tool, &archive, size, &password) {
            Ok(Ok(done)) => done,
            Ok(Err(msg)) => {
                work.discard();
                self.fatal = Some(msg);
                return Ok(());
            }
            Err(Cancelled) => {
                work.discard();
                return Err(Cancelled);
            }
        };
        self.p.files_done = out.files;
        self.p.files_total = self.p.files_total.max(out.files);
        self.p.current.clear();
        if out.password && code != 0 {
            work.discard();
            self.fatal = Some(super::protocol::NEED_PASSWORD.into());
            return Ok(());
        }
        // 7z: 1 = warnings (some files), 2+ = fatal; unrar and tar: 0 ok
        if code == 0 || (tool == Tool::SevenZip && code == 1) {
            if code == 1 {
                self.error_msg(&archive, out.tail.last().cloned().unwrap_or_default());
            }
            if stage.is_some() {
                let placed = self.place_adapted(&work, &archive);
                if placed.is_err() {
                    work.discard();
                    return placed;
                }
            } else {
                if self.removable
                    && let Err(Cancelled) = self.extracted_out(&work)
                {
                    work.discard();
                    return Err(Cancelled);
                }
                self.place_extracted(&work);
            }
            work.tidy();
            self.p.bytes_done = self.p.bytes_total;
            return Ok(());
        }
        let why = out.tail.iter().rev().find(|l| l.to_ascii_lowercase().contains("error")).or(out.tail.last()).cloned().unwrap_or_default();
        self.fatal = Some(t!("estrazione non riuscita: {}", "extraction failed: {}", why));
        // an empty folder is no use to anybody
        work.discard();
        Ok(())
    }

    /// What a tool wrote on a disk that gets pulled out, file by file.
    fn extracted_out(&mut self, work: &Unpack) -> Step<()> {
        self.p.step = "device".into();
        self.emit_progress(true);
        let base = self.base.clone();
        walk(std::slice::from_ref(&work.tmp), |path, meta| {
            if meta.is_file() {
                // told by its name in the archive
                self.finished(&base.join(path.strip_prefix(&work.tmp).unwrap_or(path)), path);
            }
            self.checkpoint()
        })?;
        self.p.step.clear();
        Ok(())
    }

    /// Only some items: the tools get the list of their names in a file,
    /// and the totals become theirs.
    fn extract_list(&mut self, archive: &Path, work: &Unpack) -> Result<Option<PathBuf>, String> {
        if self.spec.members.is_empty() {
            return Ok(None);
        }
        let all = crate::archive::members(archive).map_err(|e| e.message)?;
        let wanted: Vec<&crate::archive::Member> = all
            .iter()
            .filter(|m| self.spec.members.iter().any(|sel| m.path == *sel || (m.path.starts_with(sel.as_str()) && m.path.as_bytes().get(sel.len()) == Some(&b'/'))))
            .collect();
        self.p.bytes_total = wanted.iter().map(|m| m.size).sum();
        self.p.files_total = wanted.iter().filter(|m| !m.dir).count() as u64;
        let file = work.list_file();
        let text: String = wanted.iter().map(|m| format!("{}\n", m.raw)).collect();
        fs::write(&file, text).map_err(|e| describe(&e))?;
        Ok(Some(file))
    }

    /// Runs the extraction tool to the end, following its output for the
    /// progress and honouring pause and cancel. The exit code and what the
    /// tool said, or why it could not start.
    fn run_tool(&mut self, mut cmd: std::process::Command, tool: Tool, archive: &Path, size: u64, password: &str) -> Step<Result<(i32, ToolOutput), String>> {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        use std::sync::atomic::{AtomicU64, Ordering};
        // p7zip reads UTF-8 names right only in a UTF-8 locale
        cmd.env("LC_ALL", "en_US.utf8").env("LANG", "en_US.utf8").env("PATH", "/usr/bin:/bin:/usr/local/bin");
        let tar = matches!(tool, Tool::Tar(_));
        let password_on_stdin = !tar && !password.is_empty();
        cmd.stdin(if tar || password_on_stdin { Stdio::piped() } else { Stdio::null() });
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        // Without a controlling terminal unrar's getpass() reads the
        // password from stdin instead of a tty.
        // The tool ends with this worker, however that ends: paused, it would
        // stay stopped for good. (The signal follows this thread, which waits.)
        // SAFETY: only system calls; a fresh child is never a group leader
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
                Ok(())
            });
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Ok(Err(t!("strumento di estrazione non disponibile: {}", "extraction tool not available: {}", describe(&e)))),
        };
        if password_on_stdin
            && let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(format!("{password}\n").as_bytes());
            }
        // tar is fed through stdin, so the bytes read give the progress
        let fed = Arc::new(AtomicU64::new(0));
        let feeder = child.stdin.take().map(|mut stdin| {
            let fed = Arc::clone(&fed);
            let archive = archive.to_path_buf();
            std::thread::spawn(move || {
                let Ok(mut f) = File::open(&archive) else { return };
                let mut buf = vec![0u8; 1 << 20];
                while let Ok(n) = f.read(&mut buf) {
                    if n == 0 || stdin.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    fed.fetch_add(n as u64, Ordering::Relaxed);
                }
            })
        });
        let seen = Arc::new(Mutex::new(ToolOutput::default()));
        let mut readers = Vec::new();
        for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)].into_iter().flatten() {
            let seen = Arc::clone(&seen);
            readers.push(std::thread::spawn(move || {
                let mut stream = stream;
                let mut line = Vec::new();
                let mut byte = [0u8; 4096];
                let take = |line: &mut Vec<u8>| {
                    let text = String::from_utf8_lossy(line).trim().to_string();
                    line.clear();
                    if !text.is_empty() {
                        seen.lock().unwrap().take(&text, tool);
                    }
                };
                while let Ok(n) = stream.read(&mut byte) {
                    if n == 0 {
                        break;
                    }
                    for &b in &byte[..n] {
                        // the tools redraw their progress with \r and backspaces
                        if b == b'\n' || b == b'\r' || b == 8 {
                            take(&mut line);
                        } else {
                            line.push(b);
                        }
                    }
                }
                take(&mut line);
            }));
        }
        let pid = child.id() as libc::pid_t;
        let mut stopped = false;
        let status = loop {
            if let Ok(Some(status)) = child.try_wait() {
                break Some(status);
            }
            let (paused, cancel) = {
                let s = self.shared.state.lock().unwrap();
                (s.paused, s.cancel)
            };
            if cancel {
                // SAFETY: signalling our own child
                unsafe { libc::kill(pid, libc::SIGKILL) };
                let _ = child.wait();
                return Err(Cancelled);
            }
            if paused != stopped {
                // SAFETY: signalling our own child
                unsafe { libc::kill(pid, if paused { libc::SIGSTOP } else { libc::SIGCONT }) };
                stopped = paused;
                self.p.paused = paused;
                self.emit_progress(true);
            }
            {
                let s = seen.lock().unwrap();
                // in 128 bits: the product of two sizes passes 64 from a 4 GiB archive on
                self.p.bytes_done = if tar {
                    (u128::from(fed.load(Ordering::Relaxed).min(size)) * u128::from(self.p.bytes_total.max(1)) / u128::from(size.max(1))) as u64
                } else {
                    (u128::from(self.p.bytes_total) * u128::from(s.percent) / 100) as u64
                };
                self.p.files_done = s.files;
                self.p.current = s.last.clone();
            }
            self.emit_progress(false);
            std::thread::sleep(Duration::from_millis(150));
        };
        for r in readers {
            let _ = r.join();
        }
        if let Some(f) = feeder {
            let _ = f.join();
        }
        let out = std::mem::take(&mut *seen.lock().unwrap());
        Ok(Ok((status.and_then(|st| st.code()).unwrap_or(-1), out)))
    }

    /// Into place under the conflict rule: the chosen items, or all that
    /// came out.
    fn place_extracted(&mut self, work: &Unpack) {
        let policy = self.spec.conflict;
        let picked = !self.spec.members.is_empty();
        let moves: Vec<(PathBuf, PathBuf)> = if picked {
            self.spec.members.iter().map(|m| (work.tmp.join(m), work.target.join(m.rsplit('/').next().unwrap_or(m)))).collect()
        } else {
            fs::read_dir(&work.tmp).map(|d| d.flatten().map(|e| (e.path(), work.target.join(e.file_name()))).collect()).unwrap_or_default()
        };
        for (from, to) in moves {
            if fs::symlink_metadata(&from).is_err() {
                // the tool said fine, yet the item is not there
                if picked {
                    self.error_msg(&to, t!("non estratto dall'archivio", "not extracted from the archive"));
                }
                continue;
            }
            if let Err(e) = merge(&from, &to, policy) {
                self.error_msg(&to, describe(&e));
            }
        }
    }

    /// What was extracted elsewhere, copied to the destination under names it takes.
    fn place_adapted(&mut self, work: &Unpack, archive: &Path) -> Step<()> {
        let tops: Vec<(PathBuf, OsString)> = if self.spec.members.is_empty() {
            let here = names_in(&work.tmp);
            let names = crate::destname::fit_all(here.iter().map(String::as_str));
            here.iter().map(|n| (work.tmp.join(n), names.get(n).unwrap_or(n).into())).collect()
        } else {
            // the others of each one's folder count too, as when all of it is taken
            let all = crate::archive::members(archive).unwrap_or_default();
            let split = |m: &str| m.rsplit_once('/').map_or((String::new(), m.to_string()), |(d, n)| (d.to_string(), n.to_string()));
            let mut folders: HashMap<String, std::collections::BTreeSet<String>> = HashMap::new();
            for m in all.iter().map(|m| m.path.as_str()).chain(self.spec.members.iter().map(String::as_str)) {
                let (dir, name) = split(m);
                folders.entry(dir).or_default().insert(name);
            }
            let fitted: HashMap<&String, HashMap<String, String>> = folders.iter().map(|(d, n)| (d, crate::destname::fit_all(n.iter().map(String::as_str)))).collect();
            self.spec
                .members
                .iter()
                .map(|m| {
                    let (dir, name) = split(m);
                    let to = fitted.get(&dir).and_then(|f| f.get(&name)).unwrap_or(&name).into();
                    (work.tmp.join(m), to)
                })
                .collect()
        };
        let sources: Vec<PathBuf> = tops.iter().map(|t| t.0.clone()).collect();
        // from here it is a copy: its own totals, its names relative to that folder
        (self.p.bytes_total, self.p.bytes_done, self.p.files_total, self.p.files_done) = (0, 0, 0, 0);
        self.base = work.tmp.clone();
        self.window = (Instant::now(), 0);
        self.scan(&sources)?;
        if !self.room_for(&sources, &work.target) {
            return Ok(());
        }
        self.p.phase = "copy".into();
        self.adapt = true;
        // asking is not possible here, as in `merge`
        self.apply_all = Some(if self.spec.conflict == Policy::Ask { Policy::Rename } else { self.spec.conflict });
        for (from, name) in tops {
            self.item(&from, &work.target, &name, false, true)?;
        }
        self.p.current.clear();
        Ok(())
    }

    /// The name of the folder made for an archive, one the destination takes.
    fn stem(&self, dest: &Path, archive: &str) -> String {
        let stem = archive_stem(archive);
        if crate::destname::refuses(dest, &[]) { crate::destname::fit(stem).into_owned() } else { stem.to_string() }
    }

    // ---- delete ----

    fn delete(&mut self) -> Step<()> {
        let sources = self.spec.sources.clone();
        let recycle = self.spec.recycle.clone();
        let mut permanent = Vec::new();
        let mut last = None;
        self.p.phase = "delete".into();
        self.p.files_total = sources.len() as u64;
        // an undo says what each was when it was copied: one that changed since stays
        let seen: HashMap<PathBuf, Seen> = if self.spec.expect.len() == sources.len() { sources.iter().cloned().zip(&self.spec.expect).filter_map(|(s, e)| Some((s, e.src?))).collect() } else { HashMap::new() };
        for src in sources {
            if let Some(was) = seen.get(&src)
                && fs::symlink_metadata(&src).is_ok_and(|m| (m.len(), m.mtime()) != (was.size, was.mtime))
            {
                self.error_msg(&src, t!("è cambiato nel frattempo: resta dov'è", "it changed meanwhile: it stays where it is"));
                self.p.files_done += 1;
                continue;
            }
            // no shares at all: the user asked to delete for good
            let bin = if recycle.is_empty() { Bin::Permanent } else { recycle_target(&recycle, &src) };
            match bin {
                Bin::Recycle(root, rel) => {
                    self.p.method = "recycle".into();
                    self.p.current = self.display(&src);
                    self.checkpoint()?;
                    if let Err(e) = to_recycle(&root, &rel, &src) {
                        self.error_msg(&src, e);
                        self.delete_failed(&src, &mut last);
                    }
                    self.p.files_done += 1;
                }
                Bin::Missing => {
                    // the bin was asked for: deleting for good instead is not for us to decide
                    self.error_msg(
                        &src,
                        t!(
                            "il Cestino di DSM non può prenderlo (raggiunto da un collegamento simbolico fuori dalla cartella condivisa?): non è stato eliminato",
                            "DSM's recycle bin cannot take it (reached through a symbolic link out of the shared folder?): it was not deleted"
                        ),
                    );
                    self.p.files_done += 1;
                }
                Bin::Permanent => {
                    // counted again below, with everything inside
                    self.p.files_total -= 1;
                    permanent.push(src);
                }
            }
        }
        if permanent.is_empty() {
            return Ok(());
        }
        self.p.method = "delete".into();
        // count first, so the bar means something
        self.p.scanning = true;
        let mut total = 0u64;
        walk(&permanent, |_, _| {
            total += 1;
            if total.is_multiple_of(512) {
                self.p.files_total = self.p.files_done + total;
                self.checkpoint()?;
            }
            Ok(())
        })?;
        self.p.scanning = false;
        self.p.files_total = self.p.files_done + total;
        for src in permanent {
            let before = self.p.errors;
            self.remove_tree(&src)?;
            if self.p.errors > before {
                self.delete_failed(&src, &mut last);
            }
        }
        Ok(())
    }

    fn remove_tree(&mut self, root: &Path) -> Step<()> {
        // (path, children already removed)
        let mut stack = vec![(root.to_path_buf(), false)];
        while let Some((path, expanded)) = stack.pop() {
            self.checkpoint()?;
            let Ok(meta) = fs::symlink_metadata(&path) else {
                self.p.files_done += 1;
                continue;
            };
            if meta.is_dir() && !expanded {
                stack.push((path.clone(), true));
                match fs::read_dir(&path) {
                    Ok(rd) => {
                        for item in rd {
                            match item {
                                Ok(e) => stack.push((e.path(), false)),
                                Err(e) => {
                                    self.error(&path, &e);
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => self.error(&path, &e),
                }
                continue;
            }
            self.p.current = self.display(&path);
            let result = if meta.is_dir() { fs::remove_dir(&path) } else { fs::remove_file(&path) };
            if let Err(e) = result {
                // a folder that kept a failed child says so once, for the child
                if !(meta.is_dir() && e.raw_os_error() == Some(libc::ENOTEMPTY)) {
                    self.error(&path, &e);
                }
            }
            self.p.files_done += 1;
            if meta.is_file() {
                self.p.bytes_done += meta.len();
            }
        }
        Ok(())
    }
}

enum Decision {
    Skip,
    Overwrite,
    Rename(PathBuf),
}

const SYNORECYCLE: &str = "/usr/syno/bin/synorecycle";

/// Where a deleted item goes when the recycle bin was asked for.
#[derive(Debug, PartialEq)]
enum Bin {
    /// the share whose bin takes it, and its path inside the share
    Recycle(RecycleRoot, PathBuf),
    /// already in a recycle bin, or in Synology's @eaDir: deleted for
    /// good, as DSM does (SYNORecycleIsPathRecyclable)
    Permanent,
    /// under none of the shares: left alone, never deleted for good
    Missing,
}

/// The program that unpacks an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    SevenZip,
    Unrar,
    /// with the flag GNU tar needs for the compression
    Tar(Option<&'static str>),
}

impl Tool {
    fn of(format: Option<crate::archive::Format>) -> Self {
        match format {
            Some(crate::archive::Format::Rar) => Tool::Unrar,
            Some(crate::archive::Format::Tar(flag)) => Tool::Tar(flag),
            _ => Tool::SevenZip,
        }
    }
}

/// The command that unpacks `archive` into the folder `into`. A password
/// never goes on the command line, where `ps` shows it to everybody: 7z
/// and unrar read it from stdin (`run_tool` writes it there).
fn tool_command(tool: Tool, archive: &Path, into: &Path, list: Option<&Path>, no_password: bool) -> std::process::Command {
    match tool {
        Tool::Unrar => {
            let mut c = std::process::Command::new("unrar");
            // -y answers "use current password?" for every file after the first
            c.args(["x", "-o+", "-y"]);
            if no_password {
                // fail at once instead of asking
                c.arg("-p-");
            }
            // a list after "--" would be taken for a file name
            if let Some(l) = list {
                c.arg(OsString::from_vec([b"-n@".as_slice(), l.as_os_str().as_bytes()].concat()));
            }
            c.arg("--").arg(archive).arg(OsString::from_vec([into.as_os_str().as_bytes(), b"/"].concat()));
            c
        }
        Tool::Tar(flag) => {
            // the archive comes on stdin
            let mut c = std::process::Command::new("tar");
            c.args(["-x", "-v", "--no-same-owner", "--no-same-permissions"]);
            if let Some(flag) = flag {
                c.arg(flag);
            }
            c.arg("-f").arg("-").arg("-C").arg(into);
            if let Some(l) = list {
                c.args(["--no-recursion", "--verbatim-files-from", "-T"]).arg(l);
            }
            c
        }
        Tool::SevenZip => {
            let mut c = std::process::Command::new("7z");
            c.args(["x", "-y", "-bsp1", "-bb1", "-bse1", "-aoa", "-spd", "-scsUTF-8"]);
            if no_password {
                // an empty -p makes 7z fail at once instead of asking
                c.arg("-p");
            }
            if let Some(l) = list {
                c.arg(OsString::from_vec([b"-i@".as_slice(), l.as_os_str().as_bytes()].concat()));
            }
            c.arg(OsString::from_vec([b"-o".as_slice(), into.as_os_str().as_bytes()].concat())).arg("--").arg(archive);
            c
        }
    }
}

/// What an extraction tool said, as far as the progress cares.
#[derive(Debug, Default)]
struct ToolOutput {
    percent: u64,
    files: u64,
    /// the item in hand
    last: String,
    /// the last lines, for the error message
    tail: Vec<String>,
    /// it wants a (better) password
    password: bool,
}

impl ToolOutput {
    fn take(&mut self, text: &str, tool: Tool) {
        let low = text.to_ascii_lowercase();
        if ["wrong password", "incorrect password", "encrypted archive", "password is incorrect", "enter password"].iter().any(|w| low.contains(w)) {
            self.password = true;
        }
        // 7z: " 45% 12 - dir/file"; unrar: "Extracting  dir/file   45%"
        if let Some(pct) = text.split_whitespace().find_map(|w| w.strip_suffix('%').and_then(|n| n.parse::<u64>().ok())) {
            self.percent = self.percent.max(pct.min(100));
        }
        let file = match tool {
            // tar -v prints just the names
            Tool::Tar(_) => Some(text.to_string()).filter(|f| !f.ends_with('/')),
            // only its "Extracting" lines name files: "b.txt - use current
            // password ?" is a question
            Tool::Unrar => text
                .strip_prefix("Extracting")
                .map(|r| r.trim().trim_end_matches(|c: char| c.is_ascii_digit() || c == '%' || c == ' ' || c == '\u{8}').trim().to_string()),
            Tool::SevenZip => text.strip_prefix("- ").map(str::to_string).or_else(|| text.split_once(" - ").map(|(_, f)| f.to_string())),
        };
        if let Some(f) = file.filter(|f| !f.is_empty() && !f.starts_with("from "))
            && f != self.last {
                self.files += 1;
                self.last = f;
            }
        self.tail.push(text.to_string());
        if self.tail.len() > 12 {
            self.tail.remove(0);
        }
    }
}

/// Where an extraction happens: everything lands in a hidden folder inside
/// the target first, then moves into place under the conflict rule. The
/// same for every tool, and it lets a few items come out on their own.
struct Unpack {
    target: PathBuf,
    /// the folder made for the archive ("into a new folder")
    created: Option<PathBuf>,
    tmp: PathBuf,
}

impl Unpack {
    /// `stem`: the name of the new folder. `stage`: where the archive is opened,
    /// when not in the destination.
    fn prepare(dest: &Path, stem: &str, into_folder: bool, stage: Option<&Path>) -> io::Result<Self> {
        let mut created = None;
        let target = if into_folder {
            let dir = unique_name(dest, OsStr::new(stem), "");
            fs::create_dir(&dir)?;
            created = Some(dir.clone());
            dir
        } else {
            dest.to_path_buf()
        };
        let tmp = stage.unwrap_or(&target).join(format!("{EXTRACT_TAG}{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        if let Err(e) = fs::create_dir(&tmp) {
            if let Some(dir) = &created {
                let _ = fs::remove_dir(dir);
            }
            return Err(e);
        }
        Ok(Self { target, created, tmp })
    }

    fn list_file(&self) -> PathBuf {
        self.tmp.with_extension("list")
    }

    /// The hidden folder and the list go.
    fn tidy(&self) {
        let _ = fs::remove_dir_all(&self.tmp);
        let _ = fs::remove_file(self.list_file());
    }

    /// Nothing of the extraction stays, the folder made for it included.
    fn discard(&self) {
        self.tidy();
        if let Some(dir) = &self.created {
            let _ = fs::remove_dir_all(dir);
        }
    }
}


/// The names in a folder, those that are text.
fn names_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir).map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default()
}

/// The hidden folder of an extraction, then the worker's process id.
const EXTRACT_TAG: &str = ".synofile-x-";

/// Whether the worker an extraction folder is named after is still at work.
fn extracting(name: &OsStr) -> bool {
    let Some(pid) = name.to_str().and_then(|n| n.strip_prefix(EXTRACT_TAG)).map(|n| n.trim_end_matches(".list")) else { return false };
    pid.bytes().all(|b| b.is_ascii_digit()) && fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.starts_with("synofile"))
}

/// Whether a cleanup removes this item: a job's temporary file or
/// extraction folder, or an upload's temporary file nobody wrote to for a
/// day. `meta` is asked for only when the age matters.
fn leftover(name: &OsStr, kind: &fs::FileType, meta: impl FnOnce() -> Option<Metadata>, now: std::time::SystemTime) -> bool {
    let b = name.as_bytes();
    if !b.starts_with(b".") {
        return false;
    }
    let job_part = b.strip_suffix(PART_TAG.as_bytes()).is_some_and(|rest| rest.len() > 1 && rest.ends_with(b"."));
    if job_part || b.starts_with(EXTRACT_TAG.as_bytes()) {
        return true;
    }
    kind.is_file()
        && b.ends_with(b".synofile-upload")
        && meta().is_some_and(|m| crate::names::abandoned(&m, now))
}

/// Every item of the trees under `roots`, folders included and symlinks not
/// followed, in the order a copy takes them: a folder, then what it holds by
/// name. `visit` may stop the walk.
fn walk<E>(roots: &[PathBuf], mut visit: impl FnMut(&Path, &Metadata) -> Result<(), E>) -> Result<(), E> {
    let mut stack: Vec<PathBuf> = roots.iter().rev().cloned().collect();
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        visit(&path, &meta)?;
        if meta.is_dir()
            && let Ok(rd) = fs::read_dir(&path) {
                let from = stack.len();
                stack.extend(rd.flatten().map(|e| e.path()));
                stack[from..].sort_by(|a, b| b.file_name().cmp(&a.file_name()));
            }
    }
    Ok(())
}

/// The share whose recycle bin takes `src`, and the path inside it.
fn recycle_target(roots: &[RecycleRoot], src: &Path) -> Bin {
    let (Some(parent), Some(name)) = (src.parent(), src.file_name()) else { return Bin::Missing };
    // a personal home is reached through a symlink: compare real paths first
    if let Ok(real_parent) = fs::canonicalize(parent) {
        let real = real_parent.join(name);
        for root in roots {
            let base = fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
            if let Some(bin) = locate(root, &real, &base) {
                return bin;
            }
        }
    }
    // reached through a symlink that leaves the share: the path as given
    // still names the share, and DSM's bin can take the item as long as it
    // lives on the share's own file system (a rename, nothing copied)
    let item_dev = fs::symlink_metadata(src).ok().map(|m| m.dev());
    for root in roots {
        let same_fs = item_dev.is_some() && fs::metadata(&root.path).ok().map(|m| m.dev()) == item_dev;
        if let Some(bin) = locate(root, src, &root.path).filter(|_| same_fs) {
            return bin;
        }
    }
    Bin::Missing
}

/// Where `path` falls under `base`, the folder of `root`.
fn locate(root: &RecycleRoot, path: &Path, base: &Path) -> Option<Bin> {
    let rel = path.strip_prefix(base).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let inside_bin = rel.components().any(|c| c.as_os_str() == crate::shares::RECYCLE || c.as_os_str() == "@eaDir");
    Some(if inside_bin { Bin::Permanent } else { Bin::Recycle(root.clone(), rel.to_path_buf()) })
}

/// Hands `src` to DSM's own recycle bin: synorecycle moves it into
/// #recycle with DSM's naming for duplicates (name_HHMMSS.ext), records
/// the deletion time the cleanup policy reads (user.syno.recycle.dtime)
/// and tells DSM about the deletion. It runs as the user, like File
/// Station does. Symlinks are deleted, not kept, as DSM does.
fn to_recycle(root: &RecycleRoot, rel: &Path, src: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| describe(&e))?;
    if !Path::new(SYNORECYCLE).exists() {
        return dev_recycle(root, rel, src).map_err(|e| describe(&e));
    }
    let verb = if meta.is_dir() { "--rmdir" } else { "--unlink" };
    let output = std::process::Command::new(SYNORECYCLE)
        .arg(verb)
        .arg(format!("share={}", root.name))
        .arg(OsString::from_vec([b"rpath=".as_slice(), rel.as_os_str().as_bytes()].concat()))
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| t!("synorecycle non si avvia: {}", "synorecycle does not start: {}", describe(&e)))?;
    // synorecycle answers 0 even when it did nothing (recycle bin off): what counts is the item being gone
    if fs::symlink_metadata(src).is_ok() {
        let said = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(if said.is_empty() { t!("il cestino di DSM non ha accettato l'elemento", "DSM's recycle bin did not take the item") } else { t!("cestino di DSM: {}", "DSM recycle bin: {}", said) });
    }
    Ok(())
}

/// Development machines have no DSM: the same layout, done by hand.
fn dev_recycle(root: &RecycleRoot, rel: &Path, src: &Path) -> io::Result<()> {
    let target = root.path.join(crate::shares::RECYCLE).join(rel);
    let parent = target.parent().unwrap_or(&root.path).to_path_buf();
    fs::create_dir_all(&parent)?;
    let mut target = target;
    if fs::symlink_metadata(&target).is_ok() {
        let stamp = chrono_hms();
        let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (name[..i].to_string(), name[i..].to_string()),
            _ => (name.clone(), String::new()),
        };
        target = parent.join(format!("{stem}_{stamp}{ext}"));
        let mut n = 1;
        while fs::symlink_metadata(&target).is_ok() {
            target = parent.join(format!("{stem}_{stamp}_{n}{ext}"));
            n += 1;
        }
    }
    rename_noreplace(src, &target)
}

fn chrono_hms() -> String {
    // SAFETY: localtime_r with valid pointers
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:02}{:02}{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

/// "Foto.tar.gz" → "Foto", "dati.zip" → "dati"
pub fn archive_stem(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for ext in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tgz", ".tbz2", ".txz"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return &name[..name.len() - ext.len()];
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

/// Marks a temporary file as this live job's: an exclusive lock held as long as the file
/// is open, so another job copying the same name, or a clean-up, leaves it alone ([`in_use`]).
/// False when another has it.
pub(super) fn hold(file: &File) -> bool {
    // SAFETY: a valid descriptor; a filesystem without locks just leaves it unmarked
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    rc == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EWOULDBLOCK)
}

/// Whether a temporary file is held by a job still running ([`hold`]).
pub(super) fn in_use(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) else { return false };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    // SAFETY: a valid descriptor; the lock (if taken) goes with the descriptor
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

/// Hidden name a copy is written under before the rename into place.
fn part_name(name: &OsStr) -> OsString {
    crate::names::part_os(name, PART_TAG)
}

/// Moves an extracted item into place: folders are merged, a clash is
/// settled by the conflict rule (asking is not possible here: "ask" keeps
/// both, like the NAS does).
fn merge(from: &Path, to: &Path, policy: Policy) -> io::Result<()> {
    let Ok(old) = fs::symlink_metadata(to) else { return fs::rename(from, to) };
    let new = fs::symlink_metadata(from)?;
    if old.is_dir() && new.is_dir() {
        // one item that fails does not keep the others out: the first error is the answer
        let mut failed = None;
        for item in fs::read_dir(from)?.flatten() {
            if let Err(e) = merge(&item.path(), &to.join(item.file_name()), policy) {
                failed.get_or_insert(e);
            }
        }
        return failed.map_or(Ok(()), Err);
    }
    // a file where a folder is (or the other way round) is never replaced: said, not dropped
    if policy == Policy::Overwrite && old.is_dir() != new.is_dir() {
        return Err(io::Error::other(if old.is_dir() {
            t!("al suo posto c'è una cartella con lo stesso nome", "a folder with the same name is in its place")
        } else {
            t!("al suo posto c'è un file con lo stesso nome", "a file with the same name is in its place")
        }));
    }
    let replace = !old.is_dir()
        && !new.is_dir()
        && match policy {
            Policy::Overwrite => true,
            Policy::Newer => new.mtime() > old.mtime(),
            _ => false,
        };
    if replace {
        return fs::rename(from, to);
    }
    if matches!(policy, Policy::Skip | Policy::Newer | Policy::Overwrite) {
        return Ok(());
    }
    let parent = to.parent().unwrap_or(Path::new("."));
    fs::rename(from, unique_name(parent, to.file_name().unwrap_or_default(), ""))
}

/// "name.ext" if free, else "name (1).ext", "name (2).ext"... With a `tag`,
/// "name - Copia.ext", then "name - Copia (1).ext".
pub fn unique_name(dir: &Path, name: &OsStr, tag: &str) -> PathBuf {
    names_tried(dir, name, tag).find(|p| fs::symlink_metadata(p).is_err()).unwrap()
}

/// The names `unique_name` tries, in their order.
fn names_tried(dir: &Path, name: &OsStr, tag: &str) -> impl Iterator<Item = PathBuf> {
    let text = name.to_string_lossy();
    let (stem, ext) = match text.rfind('.') {
        Some(i) if i > 0 => (&text[..i], &text[i..]),
        _ => (&text[..], ""),
    };
    let (dir, start, ext) = (dir.to_path_buf(), format!("{stem}{tag}"), ext.to_string());
    std::iter::once(dir.join(format!("{start}{ext}"))).chain((1u64..).map(move |n| dir.join(format!("{start} ({n}){ext}"))))
}

fn timespec(sec: i64, nsec: i64) -> libc::timespec {
    libc::timespec { tv_sec: sec as _, tv_nsec: nsec as _ }
}

fn set_file_times(file: &File, meta: &Metadata) {
    let times = [timespec(meta.atime(), meta.atime_nsec()), timespec(meta.mtime(), meta.mtime_nsec())];
    // SAFETY: an open descriptor and two timespecs
    unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) };
}

fn set_times(path: &Path, meta: &Metadata) {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return };
    let times = [timespec(meta.atime(), meta.atime_nsec()), timespec(meta.mtime(), meta.mtime_nsec())];
    // SAFETY: a valid C string and two timespecs
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
}

/// What a hole reads as, compared a piece at a time.
static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];

/// Whether a file has holes: fewer blocks on the disk than its length asks for.
fn has_holes(meta: &Metadata) -> bool {
    meta.blocks().saturating_mul(512) < meta.len()
}

/// The next stretch of data of a file with holes, from `at` on: its start,
/// where the descriptor is left, and its end; both `size` when only a hole is
/// left. Where the filesystem cannot tell, all of it is data.
fn next_data(file: &File, at: u64, size: u64) -> io::Result<(u64, u64)> {
    let seek = |to: u64, whence: libc::c_int| {
        // SAFETY: an open descriptor
        let found = unsafe { libc::lseek(file.as_raw_fd(), to as libc::off_t, whence) };
        u64::try_from(found).map_err(|_| io::Error::last_os_error())
    };
    let (start, end) = match seek(at, libc::SEEK_DATA) {
        Ok(start) if start < size => (start, seek(start, libc::SEEK_HOLE).ok().filter(|end| *end > start).unwrap_or(size).min(size)),
        Ok(_) => (size, size),
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => (size, size),
        Err(_) => (at, size),
    };
    seek(start, libc::SEEK_SET)?;
    Ok((start, end))
}

/// The mount a path lives on: (mount point, filesystem type), longest match.
fn mount_of(mounts: &str, path: &Path) -> Option<(PathBuf, String)> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut f = line.split(' ');
            let (_, point, kind) = (f.next()?, f.next()?, f.next()?);
            let point = PathBuf::from(point.replace("\\040", " "));
            path.starts_with(&point).then(|| (point, kind.to_string()))
        })
        .max_by_key(|(p, _)| p.as_os_str().len())
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]).replace('.', ",") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_names() {
        let dir = std::env::temp_dir().join(format!("synofile-unique-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "").unwrap();
        assert_eq!(unique_name(&dir, OsStr::new("a.txt"), ""), dir.join("a (1).txt"));
        fs::write(dir.join("a (1).txt"), "").unwrap();
        assert_eq!(unique_name(&dir, OsStr::new("a.txt"), ""), dir.join("a (2).txt"));
        assert_eq!(unique_name(&dir, OsStr::new("a.txt"), " - Copia"), dir.join("a - Copia.txt"));
        assert_eq!(unique_name(&dir, OsStr::new(".bashrc"), ""), dir.join(".bashrc"));
        fs::write(dir.join(".bashrc"), "").unwrap();
        assert_eq!(unique_name(&dir, OsStr::new(".bashrc"), ""), dir.join(".bashrc (1)"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn part_names_stay_short() {
        let long = "è".repeat(120);
        let part = part_name(OsStr::new(&long));
        assert!(part.len() <= 255);
        assert!(part.to_str().is_some());
        assert_eq!(part_name(OsStr::new("a.txt")), OsString::from(".a.txt.synofile-part"));
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("synofile-worker-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn names_asked_for_and_checks_of_an_undo() {
        let dir = scratch("into");
        let (from, to) = (dir.join("from"), dir.join("to"));
        fs::create_dir_all(&from).unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::write(from.join("a_b"), "one").unwrap();
        fs::write(from.join("c"), "two").unwrap();
        let run = |spec: serde_json::Value| {
            let mut e = Engine::new(serde_json::from_value(spec).unwrap(), Arc::new(Shared { state: Mutex::default(), wake: Condvar::new() }));
            assert!(e.run().is_ok());
            (e.p.errors, e.fatal.take())
        };
        for op in ["copy", "move"] {
            let _ = fs::remove_file(to.join("a:b"));
            assert_eq!(run(serde_json::json!({ "op": op, "sources": [from.join("a_b"), from.join("c")], "dest": to, "into": ["a:b", "c"], "conflict": "overwrite" })), (0, None));
            assert_eq!((fs::read(to.join("a:b")).unwrap(), to.join("a_b").exists()), (b"one".to_vec(), false));
        }
        // of two to delete, the one that is no longer what it was stays
        let m = fs::metadata(to.join("c")).unwrap();
        let seen = |size| serde_json::json!({ "src": { "size": size, "mtime": m.mtime() } });
        assert_eq!(run(serde_json::json!({ "op": "delete", "sources": [to.join("a:b"), to.join("c")], "expect": [seen(99), seen(3)] })), (1, None));
        assert!(to.join("a:b").exists() && !to.join("c").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    fn delete_spec(sources: Vec<PathBuf>, recycle: Vec<RecycleRoot>) -> Spec {
        serde_json::from_value(serde_json::json!({ "op": "delete", "sources": sources, "recycle": recycle })).unwrap()
    }

    fn engine(spec: Spec) -> Engine {
        Engine::new(spec, Arc::new(Shared { state: Mutex::new(Control::default()), wake: Condvar::new() }))
    }

    #[test]
    fn finds_the_recycle_bin() {
        let dir = scratch("bin");
        let share = dir.join("share");
        fs::create_dir_all(share.join("docs")).unwrap();
        fs::create_dir_all(share.join(crate::shares::RECYCLE)).unwrap();
        fs::create_dir_all(dir.join("elsewhere")).unwrap();
        fs::create_dir_all(share.join("docs/@eaDir")).unwrap();
        for f in ["docs/a.txt", "docs/@eaDir/x", "#recycle/old.txt"] {
            fs::write(share.join(f), "").unwrap();
        }
        fs::write(dir.join("elsewhere/b.txt"), "").unwrap();
        // a folder of the share that is a symlink out of it
        std::os::unix::fs::symlink(dir.join("elsewhere"), share.join("link")).unwrap();
        let root = RecycleRoot { name: "share".into(), path: share.clone() };
        let roots = [root.clone()];
        assert_eq!(recycle_target(&roots, &share.join("docs/a.txt")), Bin::Recycle(root.clone(), PathBuf::from("docs/a.txt")));
        // already in the bin: for good, as DSM does
        assert_eq!(recycle_target(&roots, &share.join("#recycle/old.txt")), Bin::Permanent);
        assert_eq!(recycle_target(&roots, &share.join("docs/@eaDir/x")), Bin::Permanent);
        // through the symlink: the share's bin, by the path as given (same file system here)
        assert_eq!(recycle_target(&roots, &share.join("link/b.txt")), Bin::Recycle(root.clone(), PathBuf::from("link/b.txt")));
        // under no share at all
        assert_eq!(recycle_target(&roots, &dir.join("elsewhere/b.txt")), Bin::Missing);
        assert_eq!(recycle_target(&roots, &share), Bin::Missing);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recycle_asked_but_no_bin_deletes_nothing() {
        let dir = scratch("nobin");
        let share = dir.join("share");
        fs::create_dir_all(&share).unwrap();
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(outside.join("sub/f.txt"), "keep me").unwrap();
        let mut e = engine(delete_spec(vec![outside.clone()], vec![RecycleRoot { name: "share".into(), path: share }]));
        assert!(e.delete().is_ok());
        assert_eq!(e.p.errors, 1);
        assert_eq!(fs::read_to_string(outside.join("sub/f.txt")).unwrap(), "keep me");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deletes_for_good_when_asked() {
        let dir = scratch("perm");
        let victim = dir.join("victim");
        fs::create_dir_all(victim.join("a/b")).unwrap();
        fs::write(victim.join("a/b/f.txt"), "x").unwrap();
        fs::write(victim.join("g.txt"), "y").unwrap();
        let mut e = engine(delete_spec(vec![victim.clone()], Vec::new()));
        assert!(e.delete().is_ok());
        assert_eq!(e.p.errors, 0);
        assert!(fs::symlink_metadata(&victim).is_err());
        // victim, a, a/b, a/b/f.txt, g.txt
        assert_eq!((e.p.files_done, e.p.files_total), (5, 5));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn walks_whole_trees() {
        let dir = scratch("walk");
        fs::create_dir_all(dir.join("t/a")).unwrap();
        fs::write(dir.join("t/a/f"), "1234").unwrap();
        fs::write(dir.join("t/g"), "12").unwrap();
        std::os::unix::fs::symlink("/", dir.join("t/root")).unwrap();
        assert_eq!(Engine::walk_counts(&dir.join("t")), (3, 6));
        let mut seen = 0;
        let stopped = walk(&[dir.join("t")], |_, _| {
            seen += 1;
            if seen == 2 { Err("stop") } else { Ok(()) }
        });
        assert_eq!((stopped, seen), (Err("stop"), 2));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn knows_leftovers() {
        let dir = scratch("left");
        let kind = |name: &str| {
            let p = dir.join(name);
            fs::write(&p, "").unwrap();
            fs::symlink_metadata(&p).unwrap().file_type()
        };
        let now = std::time::SystemTime::now();
        let later = now + Duration::from_secs(25 * 3600);
        let fresh = || fs::metadata(&dir).ok();
        let file = kind("f");
        assert!(leftover(OsStr::new(".a.txt.synofile-part"), &file, fresh, now));
        assert!(leftover(OsStr::new(".synofile-x-123"), &file, fresh, now));
        assert!(!leftover(OsStr::new("a.synofile-part"), &file, fresh, now));
        assert!(!leftover(OsStr::new(".synofile-part"), &file, fresh, now));
        assert!(!leftover(OsStr::new("notes.txt"), &file, fresh, now));
        // uploads: only once abandoned for a day
        assert!(leftover(OsStr::new(".a.txt.k3j4h5g6.synofile-upload"), &file, fresh, later));
        assert!(!leftover(OsStr::new(".a.txt.k3j4h5g6.synofile-upload"), &file, fresh, now));
        let folder = fs::metadata(&dir).unwrap().file_type();
        assert!(!leftover(OsStr::new(".a.txt.k3j4h5g6.synofile-upload"), &folder, fresh, later));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn passwords_stay_off_the_command_line() {
        let args = |c: &std::process::Command| c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let (archive, into, list) = (Path::new("/v/a b.rar"), Path::new("/v/.synofile-x-1"), Path::new("/v/.synofile-x-1.list"));
        let unrar = tool_command(Tool::Unrar, archive, into, Some(list), false);
        assert_eq!(unrar.get_program(), "unrar");
        assert_eq!(args(&unrar), ["x", "-o+", "-y", "-n@/v/.synofile-x-1.list", "--", "/v/a b.rar", "/v/.synofile-x-1/"]);
        // no password: fail at once instead of asking
        assert!(args(&tool_command(Tool::Unrar, archive, into, None, true)).contains(&"-p-".to_string()));
        let seven = tool_command(Tool::SevenZip, Path::new("/v/a.zip"), into, None, false);
        assert!(args(&seven).iter().all(|a| !a.starts_with("-p")));
        assert!(args(&tool_command(Tool::SevenZip, Path::new("/v/a.zip"), into, None, true)).contains(&"-p".to_string()));
        let tar = tool_command(Tool::Tar(Some("-z")), Path::new("/v/a.tgz"), into, None, true);
        assert_eq!(args(&tar), ["-x", "-v", "--no-same-owner", "--no-same-permissions", "-z", "-f", "-", "-C", "/v/.synofile-x-1"]);
        assert_eq!(Tool::of(crate::archive::format("x.RAR")), Tool::Unrar);
        assert_eq!(Tool::of(crate::archive::format("x.tar.xz")), Tool::Tar(Some("-J")));
        assert_eq!(Tool::of(None), Tool::SevenZip);
    }

    #[test]
    fn follows_the_tools_output() {
        let mut out = ToolOutput::default();
        // unrar, as split on \r and backspaces; its questions are not files
        for line in ["Extracting from /v/a.rar", "Extracting  /v/x/a.txt                 6%", "OK", "b.txt - use current password ?", "Extracting  /v/x/b.txt      21%", "All OK"] {
            out.take(line, Tool::Unrar);
        }
        assert_eq!((out.files, out.last.as_str(), out.percent, out.password), (2, "/v/x/b.txt", 21, false));
        out.take("The specified password is incorrect.", Tool::Unrar);
        assert!(out.password);
        let mut out = ToolOutput::default();
        for line in [" 45% 12 - dir/file.txt", "- other.txt"] {
            out.take(line, Tool::SevenZip);
        }
        assert_eq!((out.files, out.last.as_str(), out.percent), (2, "other.txt", 45));
        let mut out = ToolOutput::default();
        for line in ["dir/", "dir/f"] {
            out.take(line, Tool::Tar(None));
        }
        assert_eq!(out.files, 1);
        for n in 0..20 {
            out.take(&format!("line {n}"), Tool::Tar(None));
        }
        assert_eq!(out.tail.len(), 12);
    }

    #[test]
    fn finds_mounts() {
        let mounts = "/dev/a / ext4 rw 0 0\n/dev/b /volume1 btrfs rw 0 0\n/dev/c /volume1/x/#snapshot btrfs ro 0 0\n";
        assert_eq!(mount_of(mounts, Path::new("/volume1/Documenti")).unwrap().0, PathBuf::from("/volume1"));
        assert_eq!(mount_of(mounts, Path::new("/volume10")).unwrap().0, PathBuf::from("/"));
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1536), "1,5 KB");
        assert_eq!(human(5 * 1024 * 1024 * 1024), "5,0 GB");
    }

    /// A folder on another file system than `scratch`'s, where there is one.
    fn elsewhere(tag: &str) -> Option<PathBuf> {
        let dir = Path::new("/dev/shm").join(format!("synofile-worker-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).ok()?;
        (fs::metadata(&dir).ok()?.dev() != fs::metadata(std::env::temp_dir()).ok()?.dev()).then_some(dir)
    }

    fn lock(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn run_job(v: serde_json::Value) -> Engine {
        let mut e = engine(serde_json::from_value(v).unwrap());
        assert!(e.transfer().is_ok());
        assert_eq!(e.p.files_done, e.p.files_total, "the bar ends full");
        assert_eq!(e.p.bytes_done, e.p.bytes_total);
        assert!(e.files.settled.iter().all(|s| *s), "every file of the list has come to something");
        e
    }

    fn root() -> bool {
        // SAFETY: geteuid has no preconditions
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_failed_move_is_ended_by_the_second_try() {
        let (a, Some(b)) = (scratch("again"), elsewhere("again")) else { return };
        if root() {
            return;
        }
        fs::create_dir_all(a.join("d/sub")).unwrap();
        for f in ["d/1", "d/sub/2", "d/sub/3"] {
            fs::write(a.join(f), f).unwrap();
        }
        lock(&a.join("d/sub/2"), 0);
        let src = a.join("d");
        let e = run_job(serde_json::json!({ "op": "move", "sources": [src], "dest": b }));
        assert_eq!((e.p.errors, e.again), (1, 1));
        assert!(a.join("d/sub/2").exists() && !a.join("d/1").exists() && !a.join("d/sub/3").exists());
        let pairs = serde_json::json!([{ "src": a.join("d/sub/2"), "dst": b.join("d/sub/2") }]);
        let again = serde_json::json!({ "op": "move", "sources": [a.join("d/sub/2")], "dest": b, "pairs": pairs, "roots": [src] });
        // still locked: it fails again, and nothing else goes
        assert_eq!(run_job(again.clone()).again, 1);
        assert!(a.join("d/sub/2").exists());
        lock(&a.join("d/sub/2"), 0o644);
        // something the user put there meanwhile keeps its folder
        fs::write(a.join("d/new"), "").unwrap();
        assert_eq!(run_job(again).p.errors, 0);
        assert_eq!(fs::read_to_string(b.join("d/sub/2")).unwrap(), "d/sub/2");
        assert!(!a.join("d/sub").exists() && a.join("d/new").exists());
        assert!(a.exists());
        for d in [a, b] {
            fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn an_original_goes_only_if_equal_to_its_copy() {
        let (a, Some(b)) = (scratch("kept"), elsewhere("kept")) else { return };
        if root() {
            return;
        }
        fs::create_dir_all(a.join("d")).unwrap();
        for f in ["d/1", "d/2", "d/3"] {
            fs::write(a.join(f), "same").unwrap();
        }
        // a folder that cannot be written to: copied, the originals stay
        lock(&a.join("d"), 0o555);
        let e = run_job(serde_json::json!({ "op": "move", "sources": [a.join("d")], "dest": b }));
        assert_eq!((e.p.errors, e.again), (3, 3));
        lock(&a.join("d"), 0o755);
        let seen = |f: &str| fs::metadata(a.join(f)).map(|m| serde_json::json!({ "size": m.len(), "mtime": m.mtime() })).unwrap();
        let was = ["d/1", "d/2", "d/3"].map(|f| (f, seen(f)));
        // a disk that rounds dates: the copy's own is not looked at
        fs::File::options().write(true).open(b.join("d/1")).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        fs::write(a.join("d/2"), "SAME").unwrap();
        fs::File::options().write(true).open(a.join("d/2")).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        fs::remove_file(b.join("d/3")).unwrap();
        let pairs: Vec<_> = was.iter().map(|(f, w)| serde_json::json!({ "src": a.join(f), "dst": b.join(f), "copied": w })).collect();
        let e = run_job(serde_json::json!({ "op": "move", "sources": [a.join("d/1")], "dest": b, "pairs": pairs, "roots": [a.join("d")] }));
        assert_eq!((e.p.errors, e.again), (2, 0));
        assert!(!a.join("d/1").exists() && a.join("d/2").exists() && a.join("d/3").exists());
        for d in [a, b] {
            fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn a_failed_item_is_not_skipped_too() {
        let dir = scratch("pipe");
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::create_dir_all(dir.join("t/s/f")).unwrap();
        // a file where a folder has its name
        fs::write(dir.join("s/f"), "x").unwrap();
        let e = run_job(serde_json::json!({ "op": "copy", "sources": [dir.join("s")], "dest": dir.join("t"), "conflict": "overwrite" }));
        assert_eq!((e.p.errors, e.p.skipped, e.again), (1, 0, 1));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_taken_out_stays_where_it_is() {
        let dir = scratch("out");
        fs::create_dir_all(dir.join("s/d/e")).unwrap();
        fs::create_dir_all(dir.join("t/d")).unwrap();
        for f in ["s/d/a", "s/d/e/b", "s/d/e/c", "t/d/a"] {
            fs::write(dir.join(f), f).unwrap();
        }
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "move", "sources": [dir.join("s/d")], "dest": dir.join("t"), "conflict": "skip" })).unwrap());
        // the rows are a, e/b, e/c: the folder e cannot be renamed whole
        e.shared.state.lock().unwrap().out.insert(2);
        assert!(e.transfer().is_ok());
        assert_eq!((e.p.skipped, e.p.errors), (2, 0));
        assert!(dir.join("s/d/e/c").exists() && !dir.join("s/d/e/b").exists() && dir.join("t/d/e/b").exists());
        assert!(!dir.join("t/d/e/c").exists());
        assert_eq!(fs::read_to_string(dir.join("t/d/a")).unwrap(), "t/d/a");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_list_follows_the_order_of_the_copy() {
        let dir = scratch("order");
        for f in ["s/b", "s/a.x", "s/a/z", "s/a/c/k", "s/c"] {
            fs::create_dir_all(dir.join(f).parent().unwrap()).unwrap();
            fs::write(dir.join(f), f).unwrap();
        }
        fs::create_dir_all(dir.join("t")).unwrap();
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [dir.join("s")], "dest": dir.join("t") })).unwrap());
        assert!(e.scan(&e.spec.sources.clone()).is_ok());
        let names: Vec<String> = e.files.paths.iter().map(|p| e.display(p)).collect();
        assert_eq!(names, ["s/a/c/k", "s/a/z", "s/a.x", "s/b", "s/c"]);
        // a folder failed or renamed whole: its files, and no others
        e.files.set_below(&dir.join("s/a"), FileState::Done, "");
        assert_eq!(e.files.settled, [true, true, false, false, false]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_move_onto_the_same_file_removes_nothing() {
        // a hard link stands for a folder reached by two ways
        let dir = scratch("same");
        for d in ["s", "t"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("s/a"), "only").unwrap();
        fs::hard_link(dir.join("s/a"), dir.join("t/a")).unwrap();
        let e = run_job(serde_json::json!({ "op": "move", "sources": [dir.join("s/a")], "dest": dir.join("t"), "conflict": "overwrite" }));
        assert_eq!((e.p.skipped, e.p.errors), (1, 0));
        assert!(dir.join("s/a").exists() && dir.join("t/a").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn originals_go_once_their_copies_are_safe() {
        let dir = scratch("settle");
        for d in ["s/d", "s/e", "t/d", "t/e"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        for f in ["s/d/f", "s/d/g", "t/d/f", "t/d/g"] {
            fs::write(dir.join(f), "1").unwrap();
        }
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "move", "sources": [dir.join("s/d")], "dest": dir.join("t") })).unwrap());
        e.made_dirs = vec![dir.join("t/d"), dir.join("t/e")];
        for item in ["d/f", "d/g", "d", "e"] {
            let m = fs::symlink_metadata(dir.join("s").join(item)).unwrap();
            let seen = Seen { size: m.len(), mtime: m.mtime() };
            e.leaving.push(Leaving { src: dir.join("s").join(item), target: dir.join("t").join(item), dir: m.is_dir(), seen, nsec: Some(m.mtime_nsec()) });
        }
        // one changed meanwhile: it stays, with its folder
        fs::write(dir.join("s/d/g"), "edited").unwrap();
        e.let_go(&leave);
        assert!(!dir.join("s/d/f").exists() && dir.join("s/d/g").exists() && !dir.join("s/e").exists());
        assert_eq!((e.p.errors, e.again, e.late), (1, 1, (1, 1)));
        // a folder that moved is no longer one to take away on a cancel
        assert_eq!(e.made_dirs, [dir.join("t/d")]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_original_stays_when_its_copy_was_not_written() {
        let dir = scratch("unwritten");
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::create_dir_all(dir.join("t")).unwrap();
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "move", "sources": [dir.join("s")], "dest": dir.join("t") })).unwrap());
        // more than are kept open at once
        let names: Vec<String> = (0..MAX_OPEN + 3).map(|i| format!("f{i}")).collect();
        for n in &names {
            fs::write(dir.join("s").join(n), n).unwrap();
            fs::write(dir.join("t").join(n), n).unwrap();
            let m = fs::symlink_metadata(dir.join("s").join(n)).unwrap();
            let seen = Seen { size: m.len(), mtime: m.mtime() };
            e.leave_later(Leaving { src: dir.join("s").join(n), target: dir.join("t").join(n), dir: false, seen, nsec: Some(m.mtime_nsec()) });
        }
        assert_eq!(e.unwritten.len(), 3);
        e.lost.insert(dir.join("s/f1"), io::Error::from_raw_os_error(libc::EIO));
        e.let_go(&leave);
        let left: Vec<_> = fs::read_dir(dir.join("s")).unwrap().map(|f| f.unwrap().file_name()).collect();
        assert_eq!(left, ["f1"]);
        assert_eq!((e.p.errors, e.again), (1, 1));
        assert!(e.lost.is_empty() && e.unwritten.is_empty() && e.leaving.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_real_file_is_waited_for() {
        let dir = scratch("opencopy");
        fs::write(dir.join("f"), "1").unwrap();
        std::os::unix::fs::symlink("f", dir.join("l")).unwrap();
        assert!(wait_written(&open_copy(&dir.join("f")).unwrap()).is_ok());
        assert!(open_copy(&dir.join("l")).is_none() && open_copy(&dir).is_none() && open_copy(&dir.join("no")).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    /// Says something only with TMPDIR on a disk that fails its writes, such
    /// as a full thin one: run it with `--ignored`.
    #[test]
    #[ignore = "needs a disk that fails"]
    fn a_failing_disk_is_noticed() {
        let dir = scratch("failing");
        fs::write(dir.join("f"), vec![7u8; 8 << 20]).unwrap();
        let f = open_copy(&dir.join("f")).unwrap();
        println!("wait: {:?}", wait_written(&f));
        // SAFETY: an open descriptor
        println!("syncfs: {}, read-only: {}", unsafe { libc::syncfs(f.as_raw_fd()) }, writeback::read_only(&f));
    }

    #[test]
    fn what_appears_meanwhile_is_not_replaced() {
        let dir = scratch("appears");
        fs::write(dir.join("a"), "new").unwrap();
        fs::write(dir.join("b"), "theirs").unwrap();
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [dir.join("a")], "dest": &dir })).unwrap());
        let meta = fs::metadata(dir.join("a")).unwrap();
        assert!(e.file(&dir.join("a"), &meta, &dir.join("b"), rename_noreplace).is_err());
        assert_eq!(fs::read_to_string(dir.join("b")).unwrap(), "theirs");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "no temporary file left");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_link_takes_the_place_of_a_file() {
        let (a, Some(b)) = (scratch("link"), elsewhere("link")) else { return };
        std::os::unix::fs::symlink("somewhere", a.join("x")).unwrap();
        fs::write(b.join("x"), "old").unwrap();
        run_job(serde_json::json!({ "op": "move", "sources": [a.join("x")], "dest": b, "conflict": "overwrite" }));
        assert_eq!(fs::read_link(b.join("x")).unwrap(), Path::new("somewhere"));
        assert!(fs::symlink_metadata(a.join("x")).is_err());
        assert_eq!(fs::read_dir(&b).unwrap().count(), 1);
        for d in [a, b] {
            fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn the_folder_of_a_killed_extraction_goes() {
        let dir = scratch("unpacked");
        fs::create_dir_all(dir.join("photos")).unwrap();
        fs::create_dir_all(dir.join("photos (1)/.synofile-x-999999999/in")).unwrap();
        fs::write(dir.join("photos (1)/.synofile-x-999999999.list"), "a").unwrap();
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "cleanup", "into_folder": true, "sources": ["/x/photos.zip"], "dest": &dir })).unwrap());
        e.cleanup();
        assert!(dir.join("photos").exists() && !dir.join("photos (1)").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn contents_settle_what_dates_cannot() {
        let d = scratch("contents");
        let (a, b) = (d.join("a"), d.join("b"));
        let put = |root: &Path, name: &str, text: &str, at: u64| {
            fs::create_dir_all(root).unwrap();
            fs::write(root.join(name), text).unwrap();
            File::options().write(true).open(root.join(name)).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(at)).unwrap();
        };
        for (name, left, right, later) in [("same", "one", "one", 0), ("date", "one", "one", 90), ("content", "one", "two", 0), ("newer", "one", "two", 90)] {
            put(&a, name, left, 1_000_000);
            put(&b, name, right, 1_000_000 + later);
        }
        let dates = |name: &str| [&a, &b].map(|root| fs::metadata(root.join(name)).unwrap().mtime());
        let job = |op: &str| {
            let spec = serde_json::json!({ "op": op, "sources": [a], "dest": b, "contents": true, "members": ["date"] });
            let mut e = engine(serde_json::from_value(spec).unwrap());
            assert!(if op == "dates" { e.dates() } else { e.compare() }.is_ok());
            e
        };
        let e = job("compare");
        assert_eq!((e.p.errors, e.p.files_done, e.p.bytes_done), (0, 4, 12));
        // only the date: nothing is copied, and the next comparison finds them equal
        assert!(dates("date")[0] != dates("date")[1]);
        let e = job("dates");
        assert_eq!((e.p.errors, e.p.files_done), (0, 1));
        assert!(dates("date")[0] == dates("date")[1]);
        assert!(dates("newer")[0] != dates("newer")[1]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn holes_stay_holes() {
        use std::os::unix::fs::FileExt;
        const MIB: u64 = 1 << 20;
        let dir = scratch("holes");
        let (src, part) = (dir.join("disk.img"), dir.join("copy"));
        for (at, size) in [([9 * MIB, 30 * MIB], 40 * MIB), ([0, 20 * MIB], 20 * MIB + 3)] {
            let made = File::create(&src).unwrap();
            made.write_all_at(&[7u8; 5000], at[0]).unwrap();
            made.write_all_at(&[8u8; 3], at[1]).unwrap();
            made.set_len(size).unwrap();
            made.sync_all().unwrap();
            if !has_holes(&made.metadata().unwrap()) {
                break; // a test folder without holes
            }
            let whole = fs::read(&src).unwrap();
            for verify in [false, true] {
                let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [src], "dest": dir, "verify": verify })).unwrap());
                e.clone_works = Some(false);
                let output = File::create(&part).unwrap();
                e.fill(&File::open(&src).unwrap(), &output, size, &part, None, Vec::new()).unwrap();
                assert!(fs::read(&part).unwrap() == whole, "verify {verify}: other contents");
                assert_eq!(e.p.bytes_done, size);
                output.sync_all().unwrap();
                assert!(output.metadata().unwrap().blocks() * 512 < 2 * MIB, "verify {verify}: written in full");
                fs::remove_file(&part).unwrap();
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_rule_on_its_way_answers_the_question() {
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "copy", "sources": ["/x"], "dest": "/y" })).unwrap());
        e.shared.state.lock().unwrap().policy = Some(Policy::Skip);
        let side = || Side { size: 1, mtime: 1, dir: false };
        let info = ConflictInfo { id: 1, name: "a".into(), path: "a".into(), source: side(), target: side(), rename_to: "b".into() };
        assert!(matches!(e.ask_info(info), Ok(Policy::Skip)));
        assert_eq!(e.policy(), Policy::Skip);
    }
}
