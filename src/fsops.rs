//! What the interface reads and the quick changes it makes, run in the CGI
//! process after it became the user.

use std::ffi::CString;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::cgi::ApiError;

/// Synology keeps thumbnails and index data in these: never shown.
pub fn is_system_name(name: &str) -> bool {
    name == "@eaDir" || name.starts_with(".synofile-") || name.ends_with(".synofile-part") || name.ends_with(".synofile-upload")
}

#[derive(Serialize)]
pub struct Entry {
    pub name: String,
    /// d directory, f file, l symlink, o anything else
    pub kind: char,
    pub size: u64,
    pub mtime: i64,
    pub mode: u32,
    /// for a symlink: whether it points to a directory
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub link_dir: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub thumb: bool,
    /// a read-only btrfs snapshot: it cannot be renamed, moved or deleted
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub readonly: bool,
    /// for a recycle bin: whether something is in it
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full: Option<bool>,
    /// owner and group, named in the listing's `users` and `groups`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// when it was made (when the file system and the kernel tell) and last read
    #[serde(skip_serializing_if = "Option::is_none")]
    pub btime: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub atime: Option<i64>,
}

fn kind(meta: &Metadata) -> char {
    let t = meta.file_type();
    if t.is_dir() {
        'd'
    } else if t.is_file() {
        'f'
    } else if t.is_symlink() {
        'l'
    } else {
        'o'
    }
}

pub fn entry(path: &Path, name: String, meta: &Metadata) -> Entry {
    let kind = kind(meta);
    let link_dir = kind == 'l' && fs::metadata(path).is_ok_and(|m| m.is_dir());
    Entry { name, kind, size: if kind == 'd' { 0 } else { meta.len() }, mtime: meta.mtime(), mode: meta.mode() & 0o7777, link_dir, thumb: false, readonly: kind == 'd' && readonly_subvolume(path, meta), full: None, uid: Some(meta.uid()), gid: Some(meta.gid()), btime: birth(path, meta), atime: Some(meta.atime()) }
}

/// When an item was made: statx where the kernel has it, else DSM's own
/// stat call (its kernel 4.4 has no statx, but DSM keeps the creation time).
pub fn birth(path: &Path, meta: &Metadata) -> Option<i64> {
    if let Ok(t) = meta.created() {
        return t.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs() as i64);
    }
    syno_birth(path, meta.file_type().is_symlink())
}

/// SYNOStat (x86_64 syscall 819, as libsynocore's SLIBCFileCreateTimeGet
/// calls it): a struct stat, then the creation time as a timespec.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn syno_birth(path: &Path, link: bool) -> Option<i64> {
    const SYS_SYNOSTAT: libc::c_long = 819;
    const STAT: libc::c_uint = 0x1;
    const CREATE_TIME: libc::c_uint = 0x8;
    const NO_FOLLOW: libc::c_uint = 1 << 28;
    // only on DSM: elsewhere the number is no call at all, or not this one
    static DSM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*DSM.get_or_init(|| Path::new("/etc.defaults/VERSION").exists()) {
        return None;
    }
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = [0u8; 0xd0];
    let flags = STAT | CREATE_TIME | if link { NO_FOLLOW } else { 0 };
    // SAFETY: a NUL-terminated path and a buffer as large as libsynocore's
    let rc = unsafe { libc::syscall(SYS_SYNOSTAT, c.as_ptr(), flags, buf.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let sec = i64::from_ne_bytes(buf[0x90..0x98].try_into().ok()?);
    // libsynocore's test: 0, -1 and 0xffffffff are no time
    (sec != 0 && sec != -1 && sec != 0xffff_ffff).then_some(sec)
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn syno_birth(_: &Path, _: bool) -> Option<i64> {
    None
}

/// Whether a folder is the top of a read-only btrfs subvolume: a snapshot
/// (btrbk's, DSM's #snapshot). Only subvolume tops (inode 256) are asked.
fn readonly_subvolume(path: &Path, meta: &Metadata) -> bool {
    const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
    // _IOR(0x94, 25, u64)
    const BTRFS_IOC_SUBVOL_GETFLAGS: libc::c_ulong = 0x8008_9419;
    const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;
    if meta.ino() != BTRFS_FIRST_FREE_OBJECTID {
        return false;
    }
    let Ok(dir) = fs::File::open(path) else { return false };
    let mut flags: u64 = 0;
    // SAFETY: an open directory and a u64 for the kernel to fill
    let rc = unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&dir), BTRFS_IOC_SUBVOL_GETFLAGS as _, &mut flags) };
    rc == 0 && flags & BTRFS_SUBVOL_RDONLY != 0
}

#[derive(Serialize)]
pub struct Listing {
    pub entries: Vec<Entry>,
    pub writable: bool,
    /// the names of the owners and groups of the entries, once each
    pub users: Names,
    pub groups: Names,
}

type Names = std::collections::BTreeMap<u32, String>;

/// The names of the owners and groups of `entries`, each looked up once.
fn owner_names<'a>(entries: impl IntoIterator<Item = &'a Entry> + Clone) -> (Names, Names) {
    crate::identity::resolve(entries.clone().into_iter().filter_map(|e| e.uid), entries.into_iter().filter_map(|e| e.gid))
}

pub fn list(dir: &Path) -> Result<Listing, ApiError> {
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(ApiError::bad_request(t!("non è una cartella", "not a folder")));
    }
    // a set: a folder of photos has thousands of entries in both
    let thumbs: std::collections::HashSet<std::ffi::OsString> =
        fs::read_dir(dir.join("@eaDir")).map(|d| d.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)?.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if is_system_name(&name) {
            continue;
        }
        let path = item.path();
        // from the folder's descriptor: no walk of the whole path for every entry
        let Ok(meta) = item.metadata() else { continue };
        let mut e = entry(&path, name, &meta);
        e.thumb = e.kind == 'f' && thumbs.contains(&item.file_name());
        if e.kind == 'd' && e.name == crate::shares::RECYCLE {
            e.full = Some(bin_full(&path));
        }
        entries.push(e);
    }
    let (users, groups) = owner_names(&entries);
    Ok(Listing { entries, writable: access(dir, libc::W_OK | libc::X_OK), users, groups })
}

/// Whether a folder shows anything: read up to the first name that counts,
/// dot-names only when `hidden`. A folder that cannot be read keeps its arrow.
pub fn has_children(dir: &Path, hidden: bool) -> bool {
    let Ok(items) = fs::read_dir(dir) else { return true };
    items.flatten().any(|i| {
        let name = i.file_name();
        let name = name.to_string_lossy();
        !is_system_name(&name) && (hidden || !name.starts_with('.'))
    })
}

/// The selection without what lies inside another selected item, nor the same
/// item twice (search results hold a folder and files of it): a copy would write
/// them twice, a move or delete would trip on the child already gone. Order kept.
/// With `links`, a symbolic link on the way up stops the walk: a job takes the
/// link, not what it leads to, so a path through it is not inside.
pub fn outermost(paths: Vec<PathBuf>, links: bool) -> Vec<PathBuf> {
    let all: std::collections::HashSet<PathBuf> = paths.iter().cloned().collect();
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|p| {
            let mut up = p.as_path();
            while let Some(parent) = up.parent() {
                if links && fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
                    break;
                }
                if all.contains(parent) {
                    return false;
                }
                up = parent;
            }
            seen.insert(p.clone())
        })
        .collect()
}

/// Whether a recycle bin holds anything: one entry read, not the whole bin.
fn bin_full(bin: &Path) -> bool {
    fs::read_dir(bin).is_ok_and(|d| d.flatten().any(|i| !is_system_name(&i.file_name().to_string_lossy())))
}

/// Whether the user may `mode` on `path`: the kernel's answer for the user's
/// permissions, or, with an administrator's CAP_DAC_OVERRIDE (which `access()`
/// leaves out for anyone but root), anything that is not read-only for everyone.
pub fn access(path: &Path, mode: i32) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: valid C string
    if unsafe { libc::access(c.as_ptr(), mode) } == 0 {
        return true;
    }
    path.exists() && crate::caps::overriding() && !(mode & libc::W_OK != 0 && read_only_place(path))
}

/// A read-only mount, or a place inside a read-only btrfs snapshot: refused
/// to root too. The snapshot is the nearest subvolume top above, same device.
fn read_only_place(path: &Path) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return true };
    // SAFETY: plain integers, for which all zeroes is a valid value
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a statvfs for the call to fill
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0 && st.f_flag & libc::ST_RDONLY != 0 {
        return true;
    }
    let Ok(start) = fs::metadata(path) else { return true };
    for dir in path.ancestors() {
        let Ok(meta) = fs::metadata(dir) else { break };
        if meta.dev() != start.dev() {
            break;
        }
        if meta.ino() == 256 {
            return readonly_subvolume(dir, &meta);
        }
    }
    false
}

/// The Synology thumbnail of a file, largest first up to `size`.
pub fn thumbnail(file: &Path, big: bool) -> Option<PathBuf> {
    let dir = file.parent()?.join("@eaDir").join(file.file_name()?);
    let names: &[&str] = if big {
        &["SYNOPHOTO_THUMB_XL.jpg", "SYNOPHOTO_THUMB_B.jpg", "SYNOPHOTO_THUMB_M.jpg"]
    } else {
        &["SYNOPHOTO_THUMB_M.jpg", "SYNOPHOTO_THUMB_SM.jpg", "SYNOPHOTO_THUMB_B.jpg", "SYNOPHOTO_THUMB_S.jpg"]
    };
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

#[derive(Serialize)]
pub struct Details {
    pub name: String,
    pub kind: char,
    pub size: u64,
    pub mtime: i64,
    pub atime: i64,
    pub ctime: i64,
    pub mode: u32,
    pub owner: String,
    pub group: String,
    pub inode: u64,
    pub links: u64,
    pub target: Option<String>,
    pub readable: bool,
    pub writable: bool,
    pub device: u64,
}

pub fn details(path: &Path) -> Result<Details, ApiError> {
    let meta = fs::symlink_metadata(path)?;
    let target = meta.file_type().is_symlink().then(|| fs::read_link(path).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default());
    let (users, groups) = crate::identity::resolve([meta.uid()], [meta.gid()]);
    Ok(Details {
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        kind: kind(&meta),
        size: meta.len(),
        mtime: meta.mtime(),
        atime: meta.atime(),
        ctime: meta.ctime(),
        mode: meta.permissions().mode() & 0o7777,
        owner: users.into_values().next().unwrap_or_default(),
        group: groups.into_values().next().unwrap_or_default(),
        inode: meta.ino(),
        links: meta.nlink(),
        target,
        readable: access(path, libc::R_OK),
        writable: access(path, libc::W_OK),
        device: meta.dev(),
    })
}

pub fn mkdir(path: &Path) -> Result<(), ApiError> {
    fs::create_dir(path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists { ApiError::conflict(t!("esiste già un elemento con questo nome", "an item with this name already exists")) } else { e.into() }
    })
}

/// Renames without ever replacing: renameat2 with RENAME_NOREPLACE, and a
/// plain check where the filesystem lacks it.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let (Ok(a), Ok(b)) = (CString::new(from.as_os_str().as_bytes()), CString::new(to.as_os_str().as_bytes())) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    const RENAME_NOREPLACE: libc::c_uint = 1;
    // SAFETY: valid C strings
    let rc = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), RENAME_NOREPLACE) };
    if rc == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EINVAL) | Some(libc::ENOSYS) => {
            // a case-only rename on a case-insensitive name is still fine
            if fs::symlink_metadata(to).is_ok() && !same_file(from, to) {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            fs::rename(from, to)
        }
        _ => Err(e),
    }
}

/// Whether two paths name one file: on exFAT, FAT or a case-folding
/// folder `a.jpg` and `A.JPG` do, and renaming one into the other only
/// changes how the name is written.
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// A rename that only changes the case of a name, where the file system
/// ignores case: through a hidden temporary name, as NOREPLACE refuses it.
fn rename_case(from: &Path, to: &Path) -> io::Result<()> {
    let name = from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = from.with_file_name(crate::names::part_name(&name, &format!("synofile-ren-{}", std::process::id())));
    rename_noreplace(from, &temp)?;
    rename_noreplace(&temp, to).inspect_err(|_| {
        let _ = rename_noreplace(&temp, from);
    })
}

pub fn rename(from: &Path, to: &Path) -> Result<(), ApiError> {
    if from != to && same_file(from, to) {
        return Ok(rename_case(from, to)?);
    }
    rename_noreplace(from, to).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists { ApiError::conflict(t!("esiste già un elemento con questo nome", "an item with this name already exists")) } else { e.into() }
    })
}

/// One rename of a batch: the old name, the new one, why it failed.
#[derive(Serialize, Debug, PartialEq)]
pub struct Renamed {
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Renames several items of `dir` at once. A new name may be the old name
/// of another item of the batch (a swap, a shift of numbers): those go
/// through a hidden temporary name first. A new name already taken by
/// something outside the batch fails that item alone; nothing is ever
/// overwritten.
pub fn rename_many(dir: &Path, pairs: &[(String, String)]) -> Vec<Renamed> {
    use std::collections::{HashMap, HashSet};
    const MAX: usize = 10000;
    if pairs.len() > MAX {
        return pairs.iter().map(|(a, b)| Renamed { from: a.clone(), to: b.clone(), error: Some(t!("troppi elementi in una volta (al massimo 10000)", "too many items at once (10000 at most)")) }).collect();
    }
    let olds: HashSet<&str> = pairs.iter().map(|(a, _)| a.as_str()).collect();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (_, b) in pairs {
        *seen.entry(b.as_str()).or_default() += 1;
    }
    let mut out: Vec<Renamed> = pairs.iter().map(|(a, b)| Renamed { from: a.clone(), to: b.clone(), error: None }).collect();
    let strict = crate::destname::refuses(dir, &[]);
    for r in out.iter_mut() {
        let refused = if strict { crate::destname::check(&r.to).err() } else { None };
        let problem = if crate::shares::valid_name(&r.from).is_err() || crate::shares::valid_name(&r.to).is_err() {
            Some(t!("nome non valido", "invalid name"))
        } else if let Some(e) = refused {
            Some(e.message)
        } else if seen[r.to.as_str()] > 1 {
            Some(t!("due elementi avrebbero lo stesso nome", "two items would get the same name"))
        } else if fs::symlink_metadata(dir.join(&r.from)).is_err() {
            Some(t!("non esiste più", "no longer exists"))
        } else if r.from != r.to && !olds.contains(r.to.as_str()) && fs::symlink_metadata(dir.join(&r.to)).is_ok() && !same_file(&dir.join(&r.from), &dir.join(&r.to)) {
            Some(t!("esiste già un elemento con questo nome", "an item with this name already exists"))
        } else {
            None
        };
        r.error = problem;
    }
    // a name that stays taken (its item fails or keeps its name) cannot be given away
    let staying: HashSet<String> = out.iter().filter(|r| r.error.is_some() || r.from == r.to).map(|r| r.from.clone()).collect();
    for r in out.iter_mut().filter(|r| r.error.is_none() && r.from != r.to && staying.contains(&r.to)) {
        r.error = Some(t!("esiste già un elemento con questo nome", "an item with this name already exists"));
    }
    let tag = format!("synofile-ren-{}", std::process::id());
    let wanted: HashSet<String> = out.iter().filter(|r| r.error.is_none() && r.from != r.to).map(|r| r.to.clone()).collect();
    // first out of the way: the items whose name another item of the batch is to take
    let mut parked: HashMap<String, std::path::PathBuf> = HashMap::new();
    for r in out.iter_mut().filter(|r| r.error.is_none() && r.from != r.to) {
        // a change of case alone, where case is ignored, goes through the side too
        if !wanted.contains(&r.from) && !same_file(&dir.join(&r.from), &dir.join(&r.to)) {
            continue;
        }
        let temp = dir.join(crate::names::part_name(&r.from, &tag));
        match rename_noreplace(&dir.join(&r.from), &temp) {
            Ok(()) => {
                parked.insert(r.from.clone(), temp);
            }
            Err(e) => r.error = Some(describe(&e)),
        }
    }
    for r in out.iter_mut().filter(|r| r.error.is_none() && r.from != r.to) {
        let src = parked.get(&r.from).cloned().unwrap_or_else(|| dir.join(&r.from));
        if let Err(e) = rename_noreplace(&src, &dir.join(&r.to)) {
            r.error = Some(if e.kind() == io::ErrorKind::AlreadyExists { t!("esiste già un elemento con questo nome", "an item with this name already exists") } else { describe(&e) });
            // back under its own name, if that is still free
            if parked.contains_key(&r.from) {
                let _ = rename_noreplace(&src, &dir.join(&r.from));
            }
        }
    }
    out
}

#[derive(Serialize, Default)]
pub struct Usage {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    pub unreadable: u64,
    /// stopped at the deadline: the numbers are a lower bound
    pub partial: bool,
}

pub fn usage(paths: &[PathBuf], budget: Duration) -> Usage {
    let deadline = Instant::now() + budget;
    let mut u = Usage::default();
    let mut stack: Vec<PathBuf> = paths.to_vec();
    while let Some(path) = stack.pop() {
        if Instant::now() > deadline {
            u.partial = true;
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            u.unreadable += 1;
            continue;
        };
        if meta.is_dir() {
            u.dirs += 1;
            match fs::read_dir(&path) {
                Ok(rd) => stack.extend(rd.flatten().filter(|e| !is_system_name(&e.file_name().to_string_lossy())).map(|e| e.path())),
                Err(_) => u.unreadable += 1,
            }
        } else {
            u.files += 1;
            u.bytes += meta.len();
        }
    }
    u
}

#[derive(Serialize)]
pub struct Hit {
    pub dir: String,
    #[serde(flatten)]
    pub entry: Entry,
}

#[derive(Serialize)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    pub scanned: u64,
    pub partial: bool,
    pub users: Names,
    pub groups: Names,
}

impl SearchResult {
    fn new(hits: Vec<Hit>, scanned: u64, partial: bool) -> Self {
        let (users, groups) = owner_names(hits.iter().map(|h| &h.entry));
        Self { hits, scanned, partial, users, groups }
    }
}

/// What the search below a folder looks for: words that must all appear
/// in the name ("mkv" finds every .mkv), or a glob with * and ?. The fuzzy
/// matching is the interface's filter, on one folder.
pub struct Pattern {
    glob: Option<Vec<char>>,
    words: Vec<String>,
    regex: Option<regex::Regex>,
    all: bool,
}

impl Pattern {
    /// Every name (an advanced search by size, date or text only).
    pub fn all() -> Self {
        Self { glob: None, words: Vec::new(), regex: None, all: true }
    }

    /// A regular expression on the name, case ignored.
    pub fn regex(q: &str) -> Result<Self, ApiError> {
        let re = regex::RegexBuilder::new(q).case_insensitive(true).size_limit(1 << 20).build().map_err(|_| ApiError::bad_request(t!("espressione regolare non valida", "invalid regular expression")))?;
        Ok(Self { glob: None, words: Vec::new(), regex: Some(re), all: false })
    }

    pub fn new(query: &str) -> Self {
        let q = query.trim().to_lowercase();
        if q.contains('*') || q.contains('?') {
            Self { glob: Some(q.chars().collect()), words: Vec::new(), regex: None, all: false }
        } else {
            Self { glob: None, words: q.split_whitespace().map(String::from).collect(), regex: None, all: false }
        }
    }

    pub fn matches(&self, name: &str) -> bool {
        if self.all {
            return true;
        }
        if let Some(re) = &self.regex {
            return re.is_match(name);
        }
        let name = name.to_lowercase();
        match &self.glob {
            Some(glob) => glob_match(glob, &name.chars().collect::<Vec<_>>()),
            None => !self.words.is_empty() && self.words.iter().all(|w| name.contains(w.as_str())),
        }
    }
}

fn glob_match(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// What an advanced search asks of an item besides its name.
#[derive(Default)]
pub struct Criteria {
    /// text inside the file, case ignored; binary files are left out
    pub text: Option<regex::bytes::Regex>,
    /// files larger than this are not read for the text
    pub text_max: u64,
    pub min: Option<u64>,
    pub max: Option<u64>,
    /// modified from / before (seconds)
    pub after: Option<i64>,
    pub before: Option<i64>,
    /// 'f' files only, 'd' folders only
    pub kind: Option<char>,
    /// extensions, lower case without the dot (files only)
    pub exts: Vec<String>,
    /// folder names not walked into
    pub skip: Vec<String>,
}

impl Criteria {
    pub fn text(needle: &str) -> Option<regex::bytes::Regex> {
        let n = needle.trim();
        if n.is_empty() {
            return None;
        }
        regex::bytes::RegexBuilder::new(&regex::escape(n)).case_insensitive(true).build().ok()
    }

    fn skips(&self, name: &str) -> bool {
        self.skip.iter().any(|s| s.eq_ignore_ascii_case(name))
    }

    /// Whether an item whose name matched is wanted (`deadline`: a long read stops there).
    fn wants(&self, path: &Path, name: &str, meta: &Metadata, deadline: Instant) -> bool {
        let dir = meta.is_dir();
        if self.kind.is_some_and(|k| (k == 'd') != dir) {
            return false;
        }
        if !self.exts.is_empty() {
            let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase());
            if dir || !ext.is_some_and(|e| self.exts.contains(&e)) {
                return false;
            }
        }
        let size = if dir { 0 } else { meta.len() };
        if self.min.is_some_and(|m| dir || size < m) || self.max.is_some_and(|m| dir || size > m) {
            return false;
        }
        if self.after.is_some_and(|a| meta.mtime() < a) || self.before.is_some_and(|b| meta.mtime() >= b) {
            return false;
        }
        match &self.text {
            Some(re) => meta.is_file() && size <= self.text_max && contains(path, re, deadline),
            None => true,
        }
    }
}

/// Whether a text file holds what `re` looks for: read in pieces, each with the end of the
/// one before (a word may lie across two); a NUL in the first 8 KB makes it binary.
fn contains(path: &Path, re: &regex::bytes::Regex, deadline: Instant) -> bool {
    use std::io::Read;
    const PIECE: usize = 256 * 1024;
    let Ok(mut f) = fs::File::open(path) else { return false };
    let mut buf = vec![0u8; PIECE + 1024];
    let mut kept = 0usize;
    let mut first = true;
    loop {
        let Ok(n) = f.read(&mut buf[kept..]) else { return false };
        if n == 0 {
            return false;
        }
        let end = kept + n;
        if first {
            first = false;
            if buf[..end.min(8192)].contains(&0) {
                return false;
            }
        }
        if re.is_match(&buf[..end]) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        // the last kilobyte goes on with the next piece
        kept = end.min(1024);
        buf.copy_within(end - kept..end, 0);
    }
}

/// Walks below `root` breadth first, so near results come first, and
/// returns the matches with their directory relative to `root`.
/// `files_only`: folders are walked but not listed (the flat view).
pub fn search(root: &Path, pattern: &Pattern, limit: usize, budget: Duration, files_only: bool, more: &Criteria) -> SearchResult {
    let deadline = Instant::now() + budget;
    let mut hits = Vec::new();
    let mut scanned = 0u64;
    let mut queue = std::collections::VecDeque::from([PathBuf::new()]);
    while let Some(rel) = queue.pop_front() {
        let Ok(rd) = fs::read_dir(root.join(&rel)) else { continue };
        for item in rd.flatten() {
            if (scanned.is_multiple_of(256) && Instant::now() > deadline) || hits.len() >= limit {
                return SearchResult::new(hits, scanned, true);
            }
            let name = item.file_name().to_string_lossy().into_owned();
            if is_system_name(&name) || name == crate::shares::RECYCLE || name == "#snapshot" {
                continue;
            }
            scanned += 1;
            let Ok(kind) = item.file_type() else { continue };
            if kind.is_dir() && !more.skips(&name) {
                queue.push_back(rel.join(&name));
            }
            if pattern.matches(&name) && !(files_only && kind.is_dir()) {
                let Ok(meta) = fs::symlink_metadata(item.path()) else { continue };
                if !more.wants(&item.path(), &name, &meta, deadline) {
                    continue;
                }
                hits.push(Hit { dir: rel.to_string_lossy().into_owned(), entry: entry(&item.path(), name, &meta) });
            }
        }
    }
    SearchResult::new(hits, scanned, false)
}

/// Space on the filesystem holding `path`: (free for the user, total).
pub fn space(path: &Path) -> Option<(u64, u64)> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: plain integers, for which all zeroes is a valid value
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a statvfs for the call to fill
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_bavail * st.f_frsize, st.f_blocks * st.f_frsize))
}

/// An I/O error in words the interface shows as they are.
/// Gives a copy the user attributes of its original (what Samba, macOS and
/// other programs keep there), but not DSM's own. Best effort: the contents
/// matter more, and not every file system keeps them.
pub fn copy_user_attrs(from: &fs::File, to: &fs::File) {
    use std::os::fd::AsRawFd;
    let (from, to) = (from.as_raw_fd(), to.as_raw_fd());
    let read = |call: &dyn Fn(*mut u8, usize) -> isize| -> Option<Vec<u8>> {
        let mut buf = vec![0u8; usize::try_from(call(std::ptr::null_mut(), 0)).ok()?];
        let n = usize::try_from(call(buf.as_mut_ptr(), buf.len())).ok()?;
        buf.truncate(n);
        Some(buf)
    };
    // SAFETY: an open descriptor and a buffer of the length given
    let Some(names) = read(&|b, n| unsafe { libc::flistxattr(from, b.cast(), n) }) else { return };
    for name in names.split(|&b| b == 0).filter(|n| n.starts_with(b"user.") && !n.starts_with(b"user.syno")) {
        let Ok(name) = CString::new(name) else { continue };
        // SAFETY: as above, and a valid C string
        if let Some(value) = read(&|b, n| unsafe { libc::fgetxattr(from, name.as_ptr(), b.cast(), n) }) {
            // SAFETY: as above
            unsafe { libc::fsetxattr(to, name.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
        }
    }
}

pub fn describe(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => t!("permesso negato", "permission denied"),
        Some(libc::ENOENT) => t!("non esiste più", "no longer exists"),
        Some(libc::EEXIST) => t!("esiste già", "already exists"),
        Some(libc::ENOSPC) => t!("spazio esaurito sul volume", "the volume is full"),
        Some(libc::EDQUOT) => t!("quota disco superata", "disk quota exceeded"),
        Some(libc::EROFS) => t!("il volume è in sola lettura", "the volume is read-only"),
        Some(libc::ENOTEMPTY) => t!("la cartella non è vuota", "the folder is not empty"),
        Some(libc::ENAMETOOLONG) => t!("nome troppo lungo", "name too long"),
        Some(libc::EISDIR) => t!("è una cartella", "is a folder"),
        Some(libc::ENOTDIR) => t!("non è una cartella", "not a folder"),
        Some(libc::EXDEV) => t!("volumi diversi", "different volumes"),
        Some(libc::EIO) => t!("errore di lettura o scrittura del disco", "disk read or write error"),
        Some(libc::ENODEV | libc::ENXIO) => t!("il disco non è più collegato", "the disk is no longer connected"),
        Some(libc::EBUSY) => t!("in uso", "in use"),
        Some(libc::ELOOP) => t!("troppi collegamenti simbolici", "too many symbolic links"),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn outermost_drops_what_is_inside() {
        let d = std::env::temp_dir().join(format!("synofile-outer-{}", std::process::id()));
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::os::unix::fs::symlink(d.join("a"), d.join("l")).unwrap();
        let v = |x: &[&str]| x.iter().map(|n| d.join(n)).collect::<Vec<_>>();
        assert_eq!(outermost(v(&["a/b/f", "a", "c", "a", "ab"]), true), v(&["a", "c", "ab"]));
        // through a link is not inside the link
        assert_eq!(outermost(v(&["l", "l/b"]), true), v(&["l", "l/b"]));
        assert_eq!(outermost(v(&["l", "l/b"]), false), v(&["l"]));
        std::fs::remove_dir_all(&d).unwrap();
    }

    use super::*;

    #[test]
    fn patterns() {
        let p = Pattern::new("fattura 2026");
        assert!(p.matches("Fattura_luce_2026.pdf"));
        assert!(!p.matches("fattura 2025.pdf"));
        assert!(Pattern::new("mkv").matches("Il Padrino (1972).MKV"));
        assert!(!Pattern::new("mkv").matches("trailer.mp4"));
        let g = Pattern::new("*.JPG");
        assert!(g.matches("IMG_0001.jpg"));
        assert!(!g.matches("IMG_0001.jpeg"));
        assert!(Pattern::new("img_00??.*").matches("IMG_0042.heic"));
        assert!(!Pattern::new("  ").matches("x"));
    }

    #[test]
    fn renames_many_with_swaps_and_shifts() {
        let dir = std::env::temp_dir().join(format!("synofile-many-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for n in ["a", "b", "1", "2", "3", "x", "taken"] {
            fs::write(dir.join(n), n).unwrap();
        }
        let p = |a: &str, b: &str| (a.to_string(), b.to_string());
        // a⇄b, 1→2→3→4, x onto a name outside the batch
        let out = rename_many(&dir, &[p("a", "b"), p("b", "a"), p("1", "2"), p("2", "3"), p("3", "4"), p("x", "taken")]);
        let read = |n: &str| fs::read_to_string(dir.join(n)).unwrap();
        assert_eq!((read("a"), read("b")), ("b".into(), "a".into()));
        assert_eq!((read("2"), read("3"), read("4")), ("1".into(), "2".into(), "3".into()));
        assert!(!dir.join("1").exists());
        assert_eq!(read("x"), "x");
        assert_eq!(read("taken"), "taken");
        assert_eq!(out.iter().filter(|r| r.error.is_some()).count(), 1);
        // two onto one name: neither goes
        let out = rename_many(&dir, &[p("a", "z"), p("b", "z")]);
        assert!(out.iter().all(|r| r.error.is_some()));
        assert!(dir.join("a").exists() && dir.join("b").exists());
        // nothing hidden left behind
        assert!(fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with('.')));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_never_replaces() {
        let dir = std::env::temp_dir().join(format!("synofile-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a"), "a").unwrap();
        fs::write(dir.join("b"), "b").unwrap();
        assert_eq!(rename_noreplace(&dir.join("a"), &dir.join("b")).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        rename_noreplace(&dir.join("a"), &dir.join("c")).unwrap();
        assert_eq!(fs::read_to_string(dir.join("c")).unwrap(), "a");
        fs::remove_dir_all(dir).unwrap();
    }
}
