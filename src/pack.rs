//! The archives "Compress…" writes besides zip: 7z (the smallest), and a tar stream through
//! gzip (read everywhere on Linux) or xz (small), which keeps permissions, owners and links.
//! All in this process, as ryfile and rynas do. Not .tar.zst: DSM has no program to open it.

use std::cell::RefCell;
use std::fs::{File, Metadata};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::num::NonZeroU64;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::zip::ZipWriter;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Zip,
    SevenZip,
    TarGz,
    TarXz,
}

impl Format {
    /// The format an archive's name asks for.
    pub fn of(name: &str) -> Option<Format> {
        let n = name.to_ascii_lowercase();
        let all = [(".zip", Format::Zip), (".7z", Format::SevenZip), (".tar.gz", Format::TarGz), (".tgz", Format::TarGz), (".tar.xz", Format::TarXz), (".txz", Format::TarXz)];
        all.iter().find(|(ext, _)| n.len() > ext.len() && n.ends_with(ext)).map(|f| f.1)
    }

    /// As the interface calls the method of a job.
    pub fn method(self, level: &str) -> &'static str {
        match self {
            Format::Zip if level == "store" => "store",
            Format::Zip => "deflate",
            Format::SevenZip => "7z",
            Format::TarGz => "tar.gz",
            Format::TarXz => "tar.xz",
        }
    }
}

/// The level of xz and 7z: past 7 the dictionary alone takes hundreds of MB for each thread.
fn lzma_level(level: &str) -> u32 {
    match level {
        "fast" => 1,
        "best" => 7,
        _ => 6,
    }
}

/// What each thread of xz and 7z compresses by itself: three times the largest dictionary
/// of the levels above, as xz does.
const BLOCK: u64 = 48 << 20;

/// The worker threads: every core but one, at most four, and as many as the memory of a
/// small NAS has room for.
fn workers() -> u32 {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let free = text.lines().find_map(|l| l.strip_prefix("MemAvailable:")?.trim().strip_suffix(" kB")?.parse::<usize>().ok()).unwrap_or(0);
    cores.saturating_sub(1).min(free / (600 << 10)).clamp(1, 4) as u32
}

/// What the job hears while an archive is written; an error from it stops all.
pub enum Step<'a> {
    /// so many bytes read of this item, of this size
    Read(&'a str, u64, u64),
    /// it is all in
    Done,
}

pub type Tell<'a> = &'a mut dyn FnMut(Step) -> io::Result<()>;

/// An archive being written, entry by entry.
pub enum Writer<W: Write + Seek> {
    Zip(ZipWriter<BufWriter<W>>, crate::zip::Level),
    Tar(Box<tar::Builder<Packed<BufWriter<W>>>>),
    Seven(Box<Seven<BufWriter<W>>>),
}

/// The compressor a tar stream goes through.
pub enum Packed<W: Write> {
    Gz(flate2::write::GzEncoder<W>),
    Xz(Box<lzma_rust2::XzWriterMt<W>>),
}

impl<W: Write> Write for Packed<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Packed::Gz(w) => w.write(buf),
            Packed::Xz(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Packed::Gz(w) => w.flush(),
            Packed::Xz(w) => w.flush(),
        }
    }
}

/// A 7z archive being written. Files are compressed together, which is what makes small
/// ones small, and keeps every thread busy: they wait here until there are enough of them.
pub struct Seven<W: Write + Seek> {
    out: sevenz_rust2::ArchiveWriter<W>,
    waiting: Vec<(sevenz_rust2::ArchiveEntry, Data)>,
    bytes: u64,
}

/// What an entry holds.
enum Data {
    /// opened when its turn comes: thousands wait
    File(PathBuf, Option<File>, u64),
    /// a link's target, which does not count for the progress
    Link(io::Cursor<Vec<u8>>),
}

/// How much of them is compressed together, and how many.
const SOLID: (u64, usize) = (256 << 20, 20_000);

/// A file read for a 7z archive, each chunk told to the job.
struct Told<'a, 'b> {
    name: String,
    data: Data,
    ended: bool,
    tell: &'a RefCell<Tell<'b>>,
}

impl Read for Told<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (n, size) = match &mut self.data {
            Data::File(path, f, size) => {
                let f = match f {
                    Some(f) => f,
                    None => f.insert(File::open(path)?),
                };
                (f.read(buf)?, *size)
            }
            Data::Link(l) => return l.read(buf),
        };
        if n > 0 {
            (self.tell.borrow_mut())(Step::Read(&self.name, size, n as u64))?;
        } else if !self.ended {
            self.ended = true;
            if let Data::File(_, f, _) = &mut self.data {
                *f = None;
            }
            (self.tell.borrow_mut())(Step::Done)?;
        }
        Ok(n)
    }
}

/// The error of the 7z library as one of the system, its code kept (a full disk).
fn seven_error(e: sevenz_rust2::Error) -> io::Error {
    match e {
        sevenz_rust2::Error::Io(e, _) | sevenz_rust2::Error::FileOpen(e, _) => e,
        e => io::Error::other(e.to_string()),
    }
}

impl<W: Write + Seek> Seven<W> {
    /// An entry with its date and its Unix mode, kept where 7-Zip keeps it: the high half of
    /// the Windows attributes, with the bit that says so.
    fn entry(name: &str, meta: &Metadata, dir: bool) -> sevenz_rust2::ArchiveEntry {
        let mut e = if dir { sevenz_rust2::ArchiveEntry::new_directory(name) } else { sevenz_rust2::ArchiveEntry::new_file(name) };
        if let Some(t) = meta.modified().ok().and_then(|t| sevenz_rust2::NtTime::try_from(t).ok()) {
            e.has_last_modified_date = true;
            e.last_modified_date = t;
        }
        e.has_windows_attributes = true;
        e.windows_attributes = (meta.mode() & 0xffff) << 16 | 0x8000 | if dir { 0x10 } else { 0x20 };
        e
    }

    /// A folder, or a file with nothing in it: no data at all in a 7z.
    fn empty(&mut self, e: sevenz_rust2::ArchiveEntry) -> io::Result<()> {
        self.out.push_archive_entry(e, None::<io::Empty>).map(|_| ()).map_err(seven_error)
    }

    fn add(&mut self, e: sevenz_rust2::ArchiveEntry, data: Data, tell: Tell) -> io::Result<()> {
        self.bytes += if let Data::File(_, _, size) = &data { *size } else { 0 };
        self.waiting.push((e, data));
        if self.bytes >= SOLID.0 || self.waiting.len() >= SOLID.1 { self.flush(tell) } else { Ok(()) }
    }

    fn flush(&mut self, tell: Tell) -> io::Result<()> {
        self.bytes = 0;
        if self.waiting.is_empty() {
            return Ok(());
        }
        let tell = RefCell::new(tell);
        // all these buffers are there at once
        let room = ((64 << 20) / self.waiting.len()).clamp(8 << 10, 256 << 10);
        let (entries, data): (Vec<_>, Vec<_>) = self
            .waiting
            .drain(..)
            .map(|(e, data)| {
                let told = Told { name: e.name().to_string(), data, ended: false, tell: &tell };
                // the library reads 4 KB at a time: from memory
                (e, io::BufReader::with_capacity(room, told).into())
            })
            .unzip();
        self.out.push_archive_entries(entries, data).map(|_| ()).map_err(seven_error)
    }
}

impl<W: Write + Seek> Writer<W> {
    /// `level`: store (zip only), fast, normal or best (not zip).
    pub fn new(file: W, format: Format, level: &str) -> io::Result<Self> {
        let out = BufWriter::with_capacity(1 << 20, file);
        Ok(match format {
            Format::Zip => Writer::Zip(ZipWriter::new(out), crate::zip::Level::parse(level)),
            Format::TarGz => {
                let l = match level {
                    "fast" => 1,
                    "best" => 9,
                    _ => 6,
                };
                Self::tar(Packed::Gz(flate2::write::GzEncoder::new(out, flate2::Compression::new(l))))
            }
            Format::TarXz => {
                let mut o = lzma_rust2::XzOptions::with_preset(lzma_level(level));
                o.set_block_size(NonZeroU64::new(BLOCK));
                Self::tar(Packed::Xz(Box::new(lzma_rust2::XzWriterMt::new(out, o, workers())?)))
            }
            Format::SevenZip => {
                let mut w = sevenz_rust2::ArchiveWriter::new(out).map_err(seven_error)?;
                w.set_content_methods(vec![sevenz_rust2::encoder_options::Lzma2Options::from_level_mt(lzma_level(level), workers(), BLOCK).into()]);
                Writer::Seven(Box::new(Seven { out: w, waiting: Vec::new(), bytes: 0 }))
            }
        })
    }

    fn tar(to: Packed<BufWriter<W>>) -> Self {
        Writer::Tar(Box::new(tar::Builder::new(to)))
    }

    fn header(meta: &Metadata, kind: tar::EntryType) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.set_mode(meta.mode() & 0o7777);
        h.set_mtime(meta.mtime().max(0) as u64);
        h.set_uid(u64::from(meta.uid()));
        h.set_gid(u64::from(meta.gid()));
        h.set_size(0);
        h.set_entry_type(kind);
        h
    }

    pub fn add_dir(&mut self, name: &str, meta: &Metadata) -> io::Result<()> {
        match self {
            Writer::Zip(z, _) => z.add_dir(name, meta.mtime(), meta.mode()),
            Writer::Tar(t) => t.append_data(&mut Self::header(meta, tar::EntryType::Directory), name, io::empty()),
            Writer::Seven(s) => s.empty(Seven::<W>::entry(name, meta, true)),
        }
    }

    pub fn add_symlink(&mut self, name: &str, meta: &Metadata, target: &Path, tell: Tell) -> io::Result<()> {
        match self {
            Writer::Zip(z, _) => z.add_symlink(name, meta.mtime(), &target.to_string_lossy())?,
            Writer::Tar(t) => t.append_link(&mut Self::header(meta, tar::EntryType::Symlink), name, target)?,
            // the link's target as its data, as 7-Zip writes it
            Writer::Seven(s) => s.add(Seven::<W>::entry(name, meta, false), Data::Link(io::Cursor::new(target.as_os_str().as_bytes().to_vec())), tell)?,
        }
        tell(Step::Done)
    }

    /// The data of `file`, which is at `path`. Answers whether the file got shorter while it was read (a tar entry
    /// is then filled with zeros to the size its header says).
    pub fn add_file(&mut self, name: &str, meta: &Metadata, path: &Path, mut file: File, tell: Tell) -> io::Result<bool> {
        let size = meta.len();
        let mut short = false;
        match self {
            Writer::Zip(z, level) => {
                let level = *level;
                z.add_file(name, meta.mtime(), meta.mode(), &mut file, level, &mut |n| tell(Step::Read(name, size, n)))?;
            }
            Writer::Tar(t) => {
                let mut h = Self::header(meta, tar::EntryType::Regular);
                h.set_size(size);
                let mut data = Exact { inner: file, name, size, left: size, short: false, tell: &mut *tell };
                t.append_data(&mut h, name, io::BufReader::with_capacity(256 << 10, &mut data))?;
                short = data.short;
            }
            // says by itself when each is done
            Writer::Seven(s) if size > 0 => {
                s.add(Seven::<W>::entry(name, meta, false), Data::File(path.to_path_buf(), None, size), tell)?;
                return Ok(false);
            }
            Writer::Seven(s) => s.empty(Seven::<W>::entry(name, meta, false))?,
        }
        tell(Step::Done)?;
        Ok(short)
    }

    /// Writes the end of the archive.
    pub fn finish(self, tell: Tell) -> io::Result<W> {
        let out = match self {
            Writer::Seven(mut s) => {
                s.flush(tell)?;
                s.out.finish()?
            }
            Writer::Zip(z, _) => z.finish()?,
            Writer::Tar(t) => match t.into_inner()? {
                Packed::Gz(w) => w.finish()?,
                Packed::Xz(w) => w.finish()?,
            },
        };
        out.into_inner().map_err(|e| e.into_error())
    }
}

/// A file's data exactly as long as its tar header says: zeros after the end when the file
/// got shorter meanwhile (`short`), nothing past it when it grew, so the archive stays
/// readable.
struct Exact<'a, 'b> {
    inner: File,
    name: &'a str,
    size: u64,
    left: u64,
    short: bool,
    tell: Tell<'b>,
}

impl Read for Exact<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let mut n = if self.short { 0 } else { self.inner.read(&mut buf[..want])? };
        if n == 0 {
            self.short = true;
            buf[..want].fill(0);
            n = want;
        }
        self.left -= n as u64;
        (self.tell)(Step::Read(self.name, self.size, n as u64))?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    #[test]
    fn the_name_says_the_format() {
        assert_eq!(Format::of("Foto.ZIP"), Some(Format::Zip));
        assert_eq!(Format::of("a.tar.gz"), Some(Format::TarGz));
        assert_eq!(Format::of("a.txz"), Some(Format::TarXz));
        assert_eq!(Format::of(".7z"), None);
        assert_eq!(Format::of("a.gz"), None);
    }

    /// Written here, taken out by the programs DSM has.
    #[test]
    fn other_programs_open_them() {
        let dir = std::env::temp_dir().join(format!("synofile-pack-{}", std::process::id()));
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("vuota")).unwrap();
        std::fs::write(src.join("perché.txt"), "ciao\n".repeat(50_000)).unwrap();
        std::fs::write(src.join("zero"), "").unwrap();
        std::fs::write(src.join("run.sh"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(src.join("run.sh"), std::fs::Permissions::from_mode(0o750)).unwrap();
        std::os::unix::fs::symlink("run.sh", src.join("link")).unwrap();
        for (ext, format) in [("7z", Format::SevenZip), ("tar.gz", Format::TarGz), ("tar.xz", Format::TarXz)] {
            let tool = if ext == "7z" { "7z" } else { "tar" };
            if Command::new(tool).arg("--help").output().is_err() {
                continue;
            }
            for level in ["fast", "normal", "best"] {
                let path = dir.join(format!("a.{ext}"));
                let (mut read, mut done) = (0, 0);
                let mut tell = |s: Step| {
                    match s {
                        Step::Read(_, _, n) => read += n,
                        Step::Done => done += 1,
                    }
                    Ok(())
                };
                let mut w = Writer::new(File::create(&path).unwrap(), format, level).unwrap();
                w.add_dir("src", &std::fs::metadata(&src).unwrap()).unwrap();
                w.add_dir("src/vuota", &std::fs::metadata(src.join("vuota")).unwrap()).unwrap();
                for f in ["perché.txt", "zero", "run.sh"] {
                    let p = src.join(f);
                    assert!(!w.add_file(&format!("src/{f}"), &p.metadata().unwrap(), &p, File::open(&p).unwrap(), &mut tell).unwrap());
                }
                w.add_symlink("src/link", &src.join("link").symlink_metadata().unwrap(), Path::new("run.sh"), &mut tell).unwrap();
                w.finish(&mut tell).unwrap();
                assert_eq!((read, done), (250_010, 4), "{ext} {level}");

                let out = dir.join("out");
                std::fs::create_dir(&out).unwrap();
                let mut c = Command::new(tool);
                if ext == "7z" { c.arg("x").arg("-y").arg(&path) } else { c.arg("-xf").arg(&path) };
                let o = c.current_dir(&out).output().unwrap();
                assert!(o.status.success(), "{ext} {level}: {}", String::from_utf8_lossy(&o.stderr));
                let out_src = out.join("src");
                assert!(out_src.join("vuota").is_dir(), "{ext}");
                assert_eq!(std::fs::read(out_src.join("zero")).unwrap(), b"", "{ext}");
                assert_eq!(std::fs::read(out_src.join("perché.txt")).unwrap(), std::fs::read(src.join("perché.txt")).unwrap());
                assert_eq!(out_src.join("run.sh").metadata().unwrap().mode() & 0o777, 0o750, "{ext}");
                assert_eq!(std::fs::read_link(out_src.join("link")).unwrap(), Path::new("run.sh"), "{ext}");
                assert_eq!(out_src.join("run.sh").metadata().unwrap().mtime(), src.join("run.sh").metadata().unwrap().mtime());
                std::fs::remove_dir_all(&out).unwrap();
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stopped_job_stops_the_archive() {
        let dir = std::env::temp_dir().join(format!("synofile-packstop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f");
        std::fs::write(&p, vec![7u8; 3 << 20]).unwrap();
        for format in [Format::SevenZip, Format::TarGz, Format::TarXz, Format::Zip] {
            let mut stop = |_: Step| Err(io::Error::from(io::ErrorKind::Interrupted));
            let mut w = Writer::new(File::create(dir.join("a")).unwrap(), format, "normal").unwrap();
            let r = w.add_file("f", &p.metadata().unwrap(), &p, File::open(&p).unwrap(), &mut stop).and_then(|_| w.finish(&mut stop).map(drop));
            assert_eq!(r.unwrap_err().kind(), io::ErrorKind::Interrupted, "{format:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
