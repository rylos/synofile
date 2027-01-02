//! Copies to a disk that gets pulled out (USB, a memory card): done only when
//! the disk has them. Left to the kernel, a copy fills the memory in a moment
//! and the bar stands at its end for minutes, or the stick is pulled out with
//! half of it missing. So each large file is sent as it is written (`Behind`),
//! of the files finished only a little may still be on its way (`Ahead`), and
//! the job ends with a wait for all of it (`sync_all`).
//!
//! The kernel of DSM (4.4) tells a failed write once, to the first who waits
//! for that file, and `syncfs` tells none: every file is waited for, and by
//! one only. A move has its own list of them (`Engine::leave_later`).

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const WINDOW: u64 = 8 << 20;
/// Of the files finished, what may not be on the disk yet: bytes, and files
/// (each is kept open).
pub const AHEAD_BYTES: u64 = 32 << 20;
pub const AHEAD_FILES: usize = 256;

/// This process's job writes on such a disk (a worker runs one job).
static REMOVABLE: AtomicBool = AtomicBool::new(false);

pub fn on_removable() {
    REMOVABLE.store(true, Ordering::Relaxed);
}

/// Sends a file to the disk a window at a time while it is written from start
/// to end, waiting for the window before. Elsewhere it does nothing.
pub struct Behind {
    on: bool,
    start: u64,
    at: u64,
    before: (u64, u64),
}

impl Behind {
    pub fn new() -> Self {
        Self { on: REMOVABLE.load(Ordering::Relaxed), start: 0, at: 0, before: (0, 0) }
    }

    /// `n` more bytes were written. An error is a write that failed.
    pub fn wrote(&mut self, file: &File, n: u64) -> io::Result<()> {
        self.at += n;
        if self.on && self.at - self.start >= WINDOW { self.send(file) } else { Ok(()) }
    }

    /// `n` more bytes are a hole.
    pub fn hole(&mut self, file: &File, n: u64) -> io::Result<()> {
        if self.on && self.at > self.start {
            self.send(file)?;
        }
        self.at += n;
        self.start = self.at;
        Ok(())
    }

    fn send(&mut self, file: &File) -> io::Result<()> {
        let now = (self.start, self.at - self.start);
        self.on = range(file, now, libc::SYNC_FILE_RANGE_WRITE)?;
        if self.on && self.before.1 > 0 {
            range(file, self.before, WAIT)?;
            // SAFETY: an open descriptor; advice only
            unsafe { libc::posix_fadvise(file.as_raw_fd(), self.before.0 as _, self.before.1 as _, libc::POSIX_FADV_DONTNEED) };
        }
        self.before = now;
        self.start = self.at;
        Ok(())
    }
}

/// A file written through `Behind`.
pub struct Followed(pub File, pub Behind);

impl Write for Followed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.0.write(buf)?;
        self.1.wrote(&self.0, n as u64)?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// For the head of a 7z, written again at the end.
impl io::Seek for Followed {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

const WAIT: libc::c_uint = libc::SYNC_FILE_RANGE_WAIT_BEFORE | libc::SYNC_FILE_RANGE_WRITE | libc::SYNC_FILE_RANGE_WAIT_AFTER;

/// `sync_file_range`; false where there is no such thing.
fn range(file: &File, (at, len): (u64, u64), flags: libc::c_uint) -> io::Result<bool> {
    loop {
        // SAFETY: an open descriptor and plain numbers
        if unsafe { libc::sync_file_range(file.as_raw_fd(), at as _, len as _, flags) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP | libc::ESPIPE | libc::EPERM) => return Ok(false),
            _ => return Err(e),
        }
    }
}

/// Waits for a file's data to reach the disk. Not a whole `fsync`, which for
/// each file would also write the journal down and empty the disk's cache: one
/// `syncfs` does that for all of them. A program's file system (NTFS on DSM)
/// needs it: there the kernel has nothing to wait for.
pub fn wait_written(file: &File) -> io::Result<()> {
    if on_fuse(file) || !range(file, (0, 0), WAIT)? { file.sync_data() } else { Ok(()) }
}

/// Everything given to the file system of `file` is on its disk, names too.
pub fn sync_all(file: &File) -> io::Result<()> {
    if on_fuse(file) {
        // its program is not told of a syncfs; of a folder it may know no sync
        let _ = file.sync_all();
    }
    // SAFETY: an open descriptor
    if unsafe { libc::syncfs(file.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // one that broke meanwhile was made read-only, and there syncfs has
    // nothing to do: it says yes
    if read_only(file) { Err(io::Error::from_raw_os_error(libc::EROFS)) } else { Ok(()) }
}

pub fn read_only(file: &File) -> bool {
    // SAFETY: plain numbers, for which zeros are a value
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor and a buffer of the right type
    unsafe { libc::fstatvfs(file.as_raw_fd(), &mut st) == 0 && st.f_flag & libc::ST_RDONLY != 0 }
}

/// Whether `file` is on a file system run by a program (NTFS on DSM).
fn on_fuse(file: &File) -> bool {
    const FUSE: u64 = 0x6573_5546;
    // SAFETY: plain numbers, for which zeros are a value
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor and a buffer of the right type
    unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) == 0 && st.f_type as u64 == FUSE }
}

struct Sent {
    file: File,
    len: u64,
    src: PathBuf,
    target: PathBuf,
}

/// A file the disk did not take after all.
pub struct Lost {
    pub src: PathBuf,
    pub target: PathBuf,
    pub error: io::Error,
}

/// The files finished that may not be on the disk yet.
#[derive(Default)]
pub struct Ahead {
    files: VecDeque<Sent>,
    bytes: u64,
}

impl Ahead {
    /// `file` is complete: it starts for the disk, and the oldest are waited
    /// for while too much is on its way.
    pub fn push(&mut self, file: File, src: &Path, target: &Path) -> Vec<Lost> {
        let len = file.metadata().map_or(0, |m| m.len());
        // SAFETY: an open descriptor; best effort, the wait reports the errors
        unsafe { libc::sync_file_range(file.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) };
        self.files.push_back(Sent { file, len, src: src.to_path_buf(), target: target.to_path_buf() });
        self.bytes += len;
        self.wait(AHEAD_BYTES, AHEAD_FILES)
    }

    pub fn finish(&mut self) -> Vec<Lost> {
        self.wait(0, 0)
    }

    fn wait(&mut self, bytes: u64, files: usize) -> Vec<Lost> {
        let mut lost = Vec::new();
        while self.bytes > bytes || self.files.len() > files {
            let Some(s) = self.files.pop_front() else { break };
            self.bytes -= s.len;
            if let Err(error) = wait_written(&s.file) {
                lost.push(Lost { src: s.src, target: s.target, error });
            }
        }
        lost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("synofile-writeback-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn little_is_left_on_its_way() {
        let dir = scratch("ahead");
        let mut ahead = Ahead::default();
        let push = |a: &mut Ahead, i: usize, len: u64| {
            let f = File::create(dir.join(i.to_string())).unwrap();
            f.set_len(len).unwrap();
            assert!(a.push(f, Path::new("a"), Path::new("b")).is_empty());
        };
        for i in 0..10 {
            push(&mut ahead, i, 5 << 20);
        }
        assert_eq!((ahead.files.len(), ahead.bytes), (6, 30 << 20));
        // one larger than all that is waited for at once, with those before it
        push(&mut ahead, 10, 40 << 20);
        assert_eq!((ahead.files.len(), ahead.bytes), (0, 0));
        for i in 11..11 + AHEAD_FILES + 20 {
            push(&mut ahead, i, 1);
        }
        assert_eq!(ahead.files.len(), AHEAD_FILES);
        assert!(ahead.finish().is_empty() && ahead.files.is_empty() && ahead.bytes == 0);
        sync_all(&File::open(&dir).unwrap()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_sent_by_windows_is_whole() {
        let dir = scratch("behind");
        let file = File::create(dir.join("f")).unwrap();
        let mut f = Followed(file, Behind { on: true, start: 0, at: 0, before: (0, 0) });
        let block: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        for _ in 0..12 {
            f.write_all(&block).unwrap();
        }
        assert_eq!((f.1.start, f.1.before), (36_000_000, (27_000_000, 9_000_000)));
        // a hole is passed over, whatever its size
        f.1.hole(&f.0, 1 << 50).unwrap();
        assert_eq!(f.1.start, f.1.at);
        let back = std::fs::read(dir.join("f")).unwrap();
        assert!(back.len() == 36_000_000 && back.chunks(block.len()).all(|c| c == block));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
