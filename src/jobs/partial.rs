//! Large copies cut short go on from where they were. While one is made, each
//! 64 MB of it is summed up; the daemon keeps the sums with what the original
//! was (`Store`), and the next worker that copies the same file to the same
//! place trusts only the part whose sums still hold.
//!
//! Nothing is waited for on the way: after a power cut the sums decide. They
//! are checked against the disk, never against the memory, which after a
//! failed write may still show what the disk does not have.

use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::Xxh3;

use crate::identity::User;

/// What one sum is of; also the smallest file worth all this.
pub const BLOCK: u64 = 64 << 20;
/// How long an unfinished copy waits to be taken up again.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// A note on a disk that never came back.
const FORGET: Duration = Duration::from_secs(90 * 24 * 3600);

/// The original, as it was when its copy began: any difference and the copy
/// starts over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub src: PathBuf,
    pub size: u64,
    pub mtime: i64,
    /// the date's fraction of a second, as its side counts it
    pub part: i64,
    /// last change of the file's record and its inode, where they can be relied on
    #[serde(default)]
    pub inode: Option<(i64, i64, u64)>,
}

impl Origin {
    pub fn of(src: &Path, file: &File, m: &Metadata) -> Self {
        let inode = matches!(fs_type(file), Some(BTRFS | EXT | XFS | TMPFS)).then(|| (m.ctime(), m.ctime_nsec(), m.ino()));
        Self { src: src.to_path_buf(), size: m.len(), mtime: m.mtime(), part: m.mtime_nsec(), inode }
    }
}

/// An unfinished copy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub part: PathBuf,
    pub origin: Origin,
    /// the disk it is on, when that has a name of its own: absent, or another
    /// one in its place, is not a copy that was removed
    #[serde(default)]
    pub disk: Option<String>,
    /// the sum of each whole block written, in hex
    #[serde(default)]
    pub sums: Vec<String>,
}

pub fn hex(sum: u128) -> String {
    format!("{sum:032x}")
}

/// Sums up a file block by block as it goes by.
#[derive(Default)]
pub struct Sums {
    now: Xxh3,
    at: u64,
    pub list: Vec<String>,
    zero: Option<String>,
}

impl Sums {
    /// From the end of the blocks already there.
    pub fn after(list: Vec<String>) -> Self {
        Self { at: list.len() as u64 * BLOCK, list, ..Default::default() }
    }

    pub fn add(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = (BLOCK - self.at % BLOCK).min(data.len() as u64) as usize;
            self.now.update(&data[..n]);
            self.at += n as u64;
            data = &data[n..];
            if self.at.is_multiple_of(BLOCK) {
                self.close();
            }
        }
    }

    /// `n` zeros, a hole: whole blocks of it are not gone through each time.
    pub fn zeros(&mut self, mut n: u64) {
        static Z: [u8; 1 << 16] = [0; 1 << 16];
        while n > 0 {
            if self.at.is_multiple_of(BLOCK) && n >= BLOCK {
                let zero = self.zero.get_or_insert_with(|| {
                    let mut h = Xxh3::new();
                    (0..BLOCK / Z.len() as u64).for_each(|_| h.update(&Z));
                    hex(h.digest128())
                });
                self.list.push(zero.clone());
                self.at += BLOCK;
                n -= BLOCK;
                continue;
            }
            let k = n.min(Z.len() as u64);
            self.add(&Z[..k as usize]);
            n -= k;
        }
    }

    fn close(&mut self) {
        self.list.push(hex(self.now.digest128()));
        self.now.reset();
    }

    /// The sums with the last, shorter block.
    pub fn finish(mut self) -> Vec<String> {
        if !self.at.is_multiple_of(BLOCK) {
            self.close();
        }
        self.list
    }
}

const BTRFS: i64 = 0x9123_683E;
const EXT: i64 = 0xEF53;
const XFS: i64 = 0x5846_5342;
const TMPFS: i64 = 0x0102_1994;
const MSDOS: i64 = 0x4d44;
const FUSE: i64 = 0x6573_5546;

fn statfs(file: &File) -> Option<libc::statfs> {
    // SAFETY: plain numbers, for which zeros are a value
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor and a buffer of the right type
    (unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } == 0).then_some(st)
}

fn fs_type(file: &File) -> Option<i64> {
    statfs(file).as_ref().map(kind)
}

// its type is another with each C library
#[allow(clippy::unnecessary_cast)]
fn kind(st: &libc::statfs) -> i64 {
    st.f_type as i64
}

/// Whether what is read back can come from the disk itself. Not from a file
/// system run by a program (NTFS on DSM), which has a memory of its own, nor
/// from one that is memory.
pub fn rereads(file: &File) -> bool {
    fs_type(file).is_some_and(|t| t != FUSE && t != TMPFS)
}

/// What a USB disk or a memory card says of itself, from its real folder in /sys, with the
/// partition and its size.
fn device_id(block: &Path) -> Option<String> {
    let read = |p: PathBuf| fs::read_to_string(p).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let it = block.ancestors().find_map(|d| {
        if let Some(vendor) = read(d.join("idVendor")) {
            let more = |f| read(d.join(f)).unwrap_or_default();
            return Some(format!("usb-{vendor}:{}-{}", more("idProduct"), more("serial")));
        }
        read(d.join("cid")).map(|c| format!("mmc-{c}"))
    })?;
    Some(format!("{it}-{}-{}", read(block.join("partition")).unwrap_or_default(), read(block.join("size"))?))
}

/// The name of the disk a folder is on, one that stays when it is plugged in again.
pub fn disk_of(dir: &Path) -> Option<String> {
    let file = File::open(dir).ok()?;
    let st = statfs(&file)?;
    match kind(&st) {
        // made from the file system's own id
        BTRFS | EXT => {
            // SAFETY: two plain 32 bit numbers, whatever their names
            let id: [u32; 2] = unsafe { std::mem::transmute(st.f_fsid) };
            Some(format!("fs-{:08x}{:08x}", id[0], id[1]))
        }
        MSDOS => {
            const FAT_IOCTL_GET_VOLUME_ID: u64 = 0x8004_7213;
            let mut id = 0u32;
            // SAFETY: an open descriptor; the call writes one 32 bit number
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), FAT_IOCTL_GET_VOLUME_ID as _, &mut id) };
            (rc == 0 && id != 0).then(|| format!("fat-{id:08x}"))
        }
        _ => {
            let dev = file.metadata().ok()?.dev();
            let sys = format!("/sys/dev/block/{}:{}", libc::major(dev), libc::minor(dev));
            // DSM has no /dev/disk/by-uuid, and elsewhere it comes a moment after the disk
            if let Some(id) = fs::canonicalize(sys).ok().and_then(|d| device_id(&d)) {
                return Some(id);
            }
            let same = |p: PathBuf| fs::metadata(&p).is_ok_and(|m| m.rdev() == dev);
            let found = fs::read_dir("/dev/disk/by-uuid").ok()?.flatten().find(|e| same(e.path()))?;
            Some(found.file_name().to_string_lossy().into_owned())
        }
    }
}

/// Writes down what is still in memory and drops it, so that the next read asks
/// the disk. False when that cannot be had.
pub fn from_disk(file: &File, len: u64) -> bool {
    if !rereads(file) || file.sync_all().is_err() {
        return false;
    }
    // SAFETY: an open descriptor; advice only
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    // advice may be ignored: looked at
    (0..len.div_ceil(BLOCK)).all(|i| !in_memory(file, i * BLOCK, BLOCK.min(len - i * BLOCK)))
}

fn in_memory(file: &File, at: u64, len: u64) -> bool {
    // SAFETY: plain call
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let mut pages = vec![0u8; len.div_ceil(page) as usize];
    // SAFETY: a mapping of its own, only looked at by mincore (never read) and undone;
    // `pages` has a byte for each of its pages
    unsafe {
        let map = libc::mmap(std::ptr::null_mut(), len as usize, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), at as libc::off_t);
        if map == libc::MAP_FAILED {
            return true;
        }
        let rc = libc::mincore(map, len as usize, pages.as_mut_ptr().cast());
        libc::munmap(map, len as usize);
        rc != 0 || pages.iter().any(|p| p & 1 != 0)
    }
}

// ---- the daemon's side ----

/// A record as kept: whose it is and the job that made it.
#[derive(Serialize, Deserialize)]
pub struct Kept {
    pub user: User,
    pub job: u64,
    pub record: Record,
}

impl Kept {
    pub fn bytes(&self) -> u64 {
        self.record.sums.len() as u64 * BLOCK
    }
}

/// One file for each record, in the package's own folder: a line that says what
/// it is, then one for each block, added as the copy goes. A line cut short by a
/// power cut, and all after it, does not count.
pub struct Store(PathBuf);

impl Store {
    pub fn new() -> Self {
        Self(crate::var_dir().join("partials"))
    }

    fn file(&self, part: &Path) -> PathBuf {
        self.0.join(hex(xxhash_rust::xxh3::xxh3_128(part.as_os_str().as_encoded_bytes())))
    }

    /// A copy begins, or goes on from the blocks in `record`.
    pub fn begin(&self, user: &User, job: u64, mut record: Record) {
        let path = self.file(&record.part);
        // someone else's is never taken over
        if self.read(&path).is_some_and(|k| k.user.uid != user.uid) {
            return;
        }
        let sums = std::mem::take(&mut record.sums);
        let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.0);
        let Ok(mut text) = serde_json::to_string(&Kept { user: user.clone(), job, record }) else { return };
        text.push('\n');
        for s in sums {
            text.push_str(&s);
            text.push('\n');
        }
        let tmp = path.with_extension("tmp");
        let written = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).and_then(|mut f| f.write_all(text.as_bytes()));
        // one that could not be written is no record: an older one would lie
        if written.and_then(|()| fs::rename(&tmp, &path)).is_err() {
            let _ = fs::remove_file(&tmp);
            let _ = fs::remove_file(&path);
        }
    }

    pub fn add(&self, user: &User, part: &Path, sum: &str) {
        let path = self.file(part);
        if !is_sum(sum) || self.head(&path).is_none_or(|k| k.user.uid != user.uid) {
            return;
        }
        let _ = fs::OpenOptions::new().append(true).open(&path).and_then(|mut f| f.write_all(format!("{sum}\n").as_bytes()));
    }

    pub fn end(&self, user: &User, part: &Path) {
        let path = self.file(part);
        if self.head(&path).is_some_and(|k| k.user.uid == user.uid) {
            let _ = fs::remove_file(path);
        }
    }

    fn head(&self, path: &Path) -> Option<Kept> {
        use std::io::BufRead;
        let mut line = String::new();
        io::BufReader::new(File::open(path).ok()?).read_line(&mut line).ok()?;
        serde_json::from_str(&line).ok()
    }

    fn read(&self, path: &Path) -> Option<Kept> {
        let text = fs::read_to_string(path).ok()?;
        let (head, rest) = text.split_once('\n')?;
        let mut kept: Kept = serde_json::from_str(head).ok()?;
        kept.record.sums = rest.split_inclusive('\n').map_while(|l| l.strip_suffix('\n').filter(|l| is_sum(l)).map(String::from)).collect();
        Some(kept)
    }

    /// Every record; the files that say nothing go.
    pub fn all(&self) -> Vec<Kept> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.0).into_iter().flatten().flatten() {
            match self.read(&e.path()) {
                Some(k) => out.push(k),
                None if e.path().extension().is_none() => {
                    let _ = fs::remove_file(e.path());
                }
                None => {}
            }
        }
        out
    }

    /// Of a job that ended: how many copies can go on, and how long they are.
    pub fn of_job(&self, job: u64) -> (usize, u64) {
        self.all().iter().filter(|k| k.job == job && !k.record.sums.is_empty()).fold((0, 0), |(n, b), k| (n + 1, b + k.bytes()))
    }

    /// Those nobody took up again in time. The ones too old even for a disk that
    /// was away are only forgotten.
    pub fn expired(&self) -> Vec<Kept> {
        self.all()
            .into_iter()
            .filter(|k| {
                let path = self.file(&k.record.part);
                let age = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
                if age > FORGET {
                    let _ = fs::remove_file(path);
                }
                age > KEEP
            })
            .collect()
    }
}

fn is_sum(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_do_not_depend_on_the_pieces() {
        let data = vec![7u8; BLOCK as usize + 1000];
        let (mut a, mut b) = (Sums::default(), Sums::default());
        a.add(&data);
        data.chunks(999_983).for_each(|c| b.add(c));
        let (a, b) = (a.finish(), b.finish());
        assert_eq!((a.len(), &a), (2, &b));
        // a hole is the zeros it reads as
        let (mut a, mut b) = (Sums::default(), Sums::default());
        a.add(b"x");
        a.add(&vec![0u8; 2 * BLOCK as usize]);
        b.add(b"x");
        b.zeros(2 * BLOCK);
        assert_eq!(a.finish(), b.finish());
        let (mut a, mut b) = (Sums::default(), Sums::default());
        a.add(&vec![0u8; BLOCK as usize]);
        b.zeros(BLOCK);
        assert_eq!(a.finish(), b.finish());
    }

    #[test]
    fn a_spoilt_record_counts_up_to_the_damage() {
        let dir = std::env::temp_dir().join(format!("synofile-partials-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store(dir.clone());
        let user: User = serde_json::from_value(serde_json::json!({ "name": "a", "uid": 1, "gid": 1, "groups": [], "home": "/" })).unwrap();
        let other: User = serde_json::from_value(serde_json::json!({ "name": "b", "uid": 2, "gid": 1, "groups": [], "home": "/" })).unwrap();
        let part = PathBuf::from("/v/.f.synofile-part");
        let origin = Origin { src: "/s/f".into(), size: 9, mtime: 1, part: 0, inode: None };
        store.begin(&user, 5, Record { part: part.clone(), origin, disk: None, sums: vec![hex(1)] });
        store.add(&user, &part, &hex(2));
        store.add(&other, &part, &hex(3));
        store.end(&other, &part);
        assert_eq!(store.all()[0].record.sums, [hex(1), hex(2)]);
        assert_eq!(store.of_job(5), (1, 2 * BLOCK));
        let path = store.file(&part);
        let text = fs::read_to_string(&path).unwrap();
        // the last line cut short, then one in the middle
        fs::write(&path, &text[..text.len() - 1]).unwrap();
        assert_eq!(store.all()[0].record.sums, [hex(1)]);
        fs::write(&path, text.replace(&hex(1), "?")).unwrap();
        assert!(store.all()[0].record.sums.is_empty());
        fs::write(&path, &text[3..]).unwrap();
        assert!(store.all().is_empty() && !path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_usb_disk_has_a_name_without_by_uuid() {
        let sys = std::env::temp_dir().join(format!("synofile-usbid-{}", std::process::id()));
        let usb = sys.join("usb2/2-1");
        let part = usb.join("2-1:1.0/host9/block/sdq/sdq1");
        fs::create_dir_all(&part).unwrap();
        for (f, text) in [("idVendor", "0781\n"), ("idProduct", "5581\n"), ("serial", "4C53\n")] {
            fs::write(usb.join(f), text).unwrap();
        }
        fs::write(part.join("partition"), "1\n").unwrap();
        fs::write(part.join("size"), "2048\n").unwrap();
        assert_eq!(device_id(&part).as_deref(), Some("usb-0781:5581-4C53-1-2048"));
        assert_eq!(device_id(&sys), None);
        fs::remove_dir_all(sys).unwrap();
    }
}
