//! Which transfers wait for which. A job waits for those before it that keep
//! the same disks or the same server busy, so two copies do not slow each
//! other down; jobs with nothing in common run together. Whatever the disks,
//! it also waits for a job that still reads, writes or removes its files:
//! nothing is deleted before it has been copied, nor copied half written.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::protocol::{Op, Spec};

/// How long a mount that does not answer may hold up a new job.
const LOOKUP: Duration = Duration::from_secs(2);

/// What a job keeps busy.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Uses {
    /// the disks and the servers whose data it moves; none when it ends at once
    keys: Vec<String>,
    /// what it reads, and takes away when `removes`
    reads: HashSet<PathBuf>,
    /// the items it makes
    writes: HashSet<PathBuf>,
    /// those of `writes` that are there already
    replaces: HashSet<PathBuf>,
    /// folders where it makes items whose names are not known yet
    into: HashSet<PathBuf>,
    removes: bool,
}

impl Uses {
    /// Looks at the disks: never called with the jobs locked.
    pub fn of(spec: &Spec) -> Self {
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        // a synchronization works in its two folders, wherever they lead
        let sources: Vec<PathBuf> = real(spec.sources.clone(), matches!(spec.op, Op::Sync | Op::Compare | Op::Dates));
        let dest = spec.dest.clone().map(|d| real(vec![d], true).remove(0));
        let mut writes = HashSet::new();
        let mut into = HashSet::new();
        if let Some(d) = &dest {
            match spec.op {
                Op::Copy | Op::Move if !spec.pairs.is_empty() => writes.extend(real(spec.pairs.iter().map(|p| p.dst.clone()).collect(), false)),
                Op::Copy | Op::Move => {
                    // about the name it will get there: two that clash get a number only in the worker
                    let fits = crate::destname::refuses(d, &spec.remotes);
                    if !spec.into.is_empty() {
                        writes.extend(spec.into.iter().map(|n| d.join(n)));
                    }
                    let name = |n: &std::ffi::OsStr| match n.to_str() {
                        Some(n) if fits => crate::destname::fit(n).into_owned().into(),
                        _ => n.to_os_string(),
                    };
                    writes.extend(sources.iter().filter_map(|s| s.file_name()).map(|n| d.join(name(n))));
                }
                // read like the other folder (see below)
                Op::Compare => {}
                Op::Sync | Op::Dates => {
                    writes.insert(d.clone());
                }
                _ => {
                    into.insert(d.clone());
                }
            }
        }
        Self {
            replaces: existing(writes.iter().cloned().collect()),
            keys: keys(spec, &sources, dest.as_deref(), &mounts),
            reads: sources.into_iter().chain(dest.filter(|_| spec.op == Op::Compare)).collect(),
            writes,
            into,
            removes: matches!(spec.op, Op::Move | Op::Delete | Op::Perms),
        }
    }

    /// Whether this job must not start before `before` is over: they touch
    /// the same files, and one of the two changes them.
    pub fn needs(&self, before: &Uses) -> bool {
        let holds = |paths: &HashSet<PathBuf>, dirs: &HashSet<PathBuf>| under(dirs, paths);
        ((self.removes || before.removes) && touch(&self.reads, &before.reads))
            || touch(&self.reads, &before.writes)
            || touch(&self.writes, &before.writes)
            // nor is a file replaced while it is read. A new one may well go
            // into a folder being copied: a long backup would hold up all
            // that is put in there
            || under(&before.reads, &self.writes)
            || under(&self.replaces, &before.reads)
            || (before.removes && under(&self.writes, &before.reads))
            || holds(&self.reads, &before.into)
            || (before.removes && under(&self.into, &before.reads))
            || under(&self.into, &before.writes)
    }

    /// Whether the two must keep their order: one needs the other.
    pub fn tied(&self, other: &Uses) -> bool {
        self.needs(other) || other.needs(self)
    }

    /// Whether the job works anywhere in `dirs` (the folders of a disk about to be ejected).
    pub fn inside(&self, dirs: &HashSet<PathBuf>) -> bool {
        [&self.reads, &self.writes, &self.into].iter().any(|paths| under(paths, dirs))
    }

    /// Whether the two would keep the same disk or server busy.
    pub fn shares(&self, other: &Uses) -> bool {
        self.keys.iter().any(|k| other.keys.contains(k))
    }
}

/// Whether one of `paths` is, or is inside, one of `tops`.
fn under(paths: &HashSet<PathBuf>, tops: &HashSet<PathBuf>) -> bool {
    !tops.is_empty() && paths.iter().any(|p| p.ancestors().any(|a| tops.contains(a)))
}

/// Whether a path of one set is, holds or is inside a path of the other.
fn touch(a: &HashSet<PathBuf>, b: &HashSet<PathBuf>) -> bool {
    under(a, b) || under(b, a)
}

/// `dirs` with their links followed, as the paths in `Uses` are.
pub fn real_dirs(dirs: Vec<PathBuf>) -> HashSet<PathBuf> {
    real(dirs, true).into_iter().collect()
}

/// The paths with the links in their folders followed, so that two names of
/// one place compare equal; as given when the disk does not answer in time.
/// An item that is a link stays the link; not so one of `folders`, where
/// the job works inside.
fn real(paths: Vec<PathBuf>, folders: bool) -> Vec<PathBuf> {
    let (tx, rx) = std::sync::mpsc::channel();
    let work = paths.clone();
    std::thread::spawn(move || {
        let mut dirs = std::collections::HashMap::new();
        let found = work
            .into_iter()
            .map(|p| {
                if crate::remote::is_remote(&p) {
                    return p;
                }
                if folders {
                    return real_dir(&p);
                }
                let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { return p };
                let dir = dirs.entry(dir.to_path_buf()).or_insert_with(|| real_dir(dir));
                dir.join(name)
            })
            .collect::<Vec<_>>();
        let _ = tx.send(found);
    });
    rx.recv_timeout(LOOKUP).unwrap_or(paths)
}

/// Those of the paths that are there; none when the disk does not answer in
/// time, nor on a server.
fn existing(paths: Vec<PathBuf>) -> HashSet<PathBuf> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let found = paths.into_iter().filter(|p| !crate::remote::is_remote(p) && std::fs::symlink_metadata(p).is_ok()).collect();
        let _ = tx.send(found);
    });
    rx.recv_timeout(LOOKUP).unwrap_or_default()
}

/// A folder with its links followed. One that a job before this will make is
/// not there yet: what there is of its path counts.
fn real_dir(dir: &Path) -> PathBuf {
    for up in dir.ancestors() {
        if let Ok(found) = std::fs::canonicalize(up) {
            return found.join(dir.strip_prefix(up).unwrap_or(Path::new("")));
        }
    }
    dir.to_path_buf()
}

/// A disk counts where it is written to; where it is only read from, when two
/// readers get in each other's way: a spinning disk, a USB drive, a server.
fn keys(spec: &Spec, sources: &[PathBuf], dest: Option<&Path>, mounts: &str) -> Vec<String> {
    if matches!(spec.op, Op::Delete | Op::Cleanup | Op::Perms | Op::Dates) || at_once(spec, sources, dest, mounts) {
        return Vec::new();
    }
    let mut dirs: Vec<(&Path, bool)> = sources.iter().filter_map(|s| s.parent()).map(|d| (d, false)).collect();
    dirs.sort();
    dirs.dedup();
    dirs.extend(dest.map(|d| (d, spec.op != Op::Compare)));
    let mut out = Vec::new();
    for (dir, written) in dirs {
        for key in place_keys(dir, written, &spec.remotes, mounts) {
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    // one server may be given by name here and by address there
    let hosts: Vec<String> = out.iter().filter_map(|k| k.strip_prefix("net:")).map(String::from).collect();
    for key in hosts.iter().flat_map(|h| addresses(h)) {
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

/// The addresses of a server as keys; none when the name is not resolved in time.
fn addresses(host: &str) -> Vec<String> {
    use std::net::ToSocketAddrs;
    let (tx, rx) = std::sync::mpsc::channel();
    let host = host.to_string();
    std::thread::spawn(move || {
        let found = (host.as_str(), 0).to_socket_addrs().map(|a| a.map(|a| format!("net:{}", a.ip())).collect());
        let _ = tx.send(found.unwrap_or_default());
    });
    rx.recv_timeout(LOOKUP).unwrap_or_default()
}

/// A job that moves no data: a move inside one file system or one server, and
/// on btrfs a copy inside one volume, which shares the data (unless every
/// copy is to be read back).
fn at_once(spec: &Spec, sources: &[PathBuf], dest: Option<&Path>, mounts: &str) -> bool {
    let (Some(dest), Op::Copy | Op::Move | Op::Sync) = (dest, spec.op) else { return false };
    if let Some((id, _)) = crate::remote::split_path(dest) {
        return spec.op == Op::Move && sources.iter().all(|s| crate::remote::split_path(s).is_some_and(|(i, _)| i == id));
    }
    let Some(target) = mount_of(dest, mounts) else { return false };
    let clones = target.kind == "btrfs" && !spec.verify;
    (clones || spec.op == Op::Move && target.kind != "btrfs")
        && sources.iter().all(|s| !crate::remote::is_remote(s) && s.parent().and_then(|d| mount_of(d, mounts)).is_some_and(|m| m.volume() == target.volume()))
}

fn place_keys(dir: &Path, written: bool, remotes: &[crate::remote::Conn], mounts: &str) -> Vec<String> {
    if let Some((id, _)) = crate::remote::split_path(dir) {
        let host = remotes.iter().find(|c| c.id == id).map(|c| c.host.clone()).filter(|h| !h.is_empty()).unwrap_or(id);
        return vec![format!("net:{}", host.to_lowercase())];
    }
    let mut place = dir.to_path_buf();
    // an encrypted shared folder is mounted from a folder of its volume
    for _ in 0..4 {
        let Some(m) = mount_of(&place, mounts) else { return Vec::new() };
        if m.network {
            return vec![format!("net:{}", host_of(&m.source).to_lowercase())];
        }
        if m.kind == "ecryptfs" && m.source.starts_with('/') && !Path::new(&m.source).starts_with(&m.at) {
            place = PathBuf::from(m.source);
            continue;
        }
        let disks = m.disks();
        // no disk to be seen under it: the volume itself
        if disks.is_empty() {
            return vec![format!("vol:{}", m.volume())];
        }
        return disks.into_iter().filter(|d| written || d.slow).map(|d| format!("disk:{}", d.name)).collect();
    }
    Vec::new()
}

#[derive(Debug, PartialEq)]
struct Mount {
    at: PathBuf,
    kind: String,
    source: String,
    network: bool,
}

impl Mount {
    /// What tells one file system from another: its device, or where it is
    /// mounted when it has none (every tmpfs has the source "tmpfs").
    fn volume(&self) -> &str {
        if self.network || self.source.starts_with('/') { &self.source } else { self.at.to_str().unwrap_or(&self.source) }
    }

    fn disks(&self) -> Vec<Disk> {
        let mut disks = Vec::new();
        if self.source.starts_with("/dev/")
            && let Ok(meta) = std::fs::metadata(&self.source)
        {
            let (major, minor) = (libc::major(meta.rdev()), libc::minor(meta.rdev()));
            let device = PathBuf::from(format!("/sys/dev/block/{major}:{minor}"));
            let members = if self.kind == "btrfs" { btrfs_members(&device, Path::new("/sys/fs/btrfs")) } else { Vec::new() };
            if members.is_empty() {
                disks_of(&device, &mut disks, 0);
            }
            members.iter().for_each(|d| disks_of(d, &mut disks, 0));
        }
        disks
    }
}

/// The file system a folder is on.
pub fn fs_kind(dir: &Path) -> Option<String> {
    mount_of(&real_dir(dir), &std::fs::read_to_string("/proc/self/mountinfo").ok()?).map(|m| m.kind)
}

/// Whether a folder is on a disk that gets pulled out.
pub fn removable(dir: &Path) -> bool {
    // a test disk, which is none (debug builds only)
    if cfg!(debug_assertions) && std::env::var_os("SYNOFILE_DEV_REMOVABLE").is_some_and(|d| dir.starts_with(d)) {
        return true;
    }
    std::fs::read_to_string("/proc/self/mountinfo").ok().and_then(|t| mount_of(&real_dir(dir), &t)).is_some_and(|m| m.disks().iter().any(|d| d.external))
}

/// The mount holding `p`, from /proc/self/mountinfo. The last line wins
/// among equals: it hides the others at the same place.
fn mount_of(p: &Path, mounts: &str) -> Option<Mount> {
    let mut best: Option<(usize, Mount)> = None;
    for line in mounts.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let Some(sep) = f.iter().position(|x| *x == "-") else { continue };
        let (Some(at), Some(kind), Some(source)) = (f.get(4), f.get(sep + 1), f.get(sep + 2)) else { continue };
        let at = PathBuf::from(unescape(at));
        let depth = at.components().count();
        if p.starts_with(&at) && best.as_ref().is_none_or(|b| depth >= b.0) {
            let network = matches!(*kind, "cifs" | "smb3" | "nfs" | "nfs4" | "davfs" | "9p") || kind.starts_with("fuse.");
            best = Some((depth, Mount { at, kind: kind.to_string(), source: unescape(source), network }));
        }
    }
    best.map(|b| b.1)
}

/// Spaces and the like are written `\040` in the mount table.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let code = (b[i] == b'\\').then(|| s.get(i + 1..i + 4)).flatten().and_then(|o| u8::from_str_radix(o, 8).ok());
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The server in a mount's source: `//nas/share`, `nas:/path`, `me@nas:/path`.
fn host_of(source: &str) -> &str {
    let s = source.strip_prefix("//").unwrap_or(source);
    let s = s.split(['/', ':']).next().unwrap_or(s);
    s.rsplit('@').next().unwrap_or(s)
}

/// The devices of the btrfs that `device` is part of: the mount names only one.
fn btrfs_members(device: &Path, all: &Path) -> Vec<PathBuf> {
    let Some(name) = std::fs::canonicalize(device).ok().and_then(|d| d.file_name().map(|n| n.to_os_string())) else { return Vec::new() };
    for fs in std::fs::read_dir(all).into_iter().flatten().flatten() {
        let devices = fs.path().join("devices");
        if devices.join(&name).exists() {
            return std::fs::read_dir(devices).into_iter().flatten().flatten().map(|e| e.path()).collect();
        }
    }
    Vec::new()
}

/// A physical disk.
struct Disk {
    name: String,
    /// two readers slow it down
    slow: bool,
    external: bool,
}

/// The physical disks under a block device (a volume, its RAID, a partition).
fn disks_of(sys: &Path, out: &mut Vec<Disk>, depth: u32) {
    let Ok(mut dir) = std::fs::canonicalize(sys) else { return };
    if dir.join("partition").exists() {
        dir.pop();
    }
    let under: Vec<PathBuf> = std::fs::read_dir(dir.join("slaves")).into_iter().flatten().flatten().map(|e| e.path()).collect();
    if !under.is_empty() && depth < 10 {
        under.iter().for_each(|u| disks_of(u, out, depth + 1));
        return;
    }
    let is = |f: &str| std::fs::read_to_string(dir.join(f)).is_ok_and(|t| t.trim() == "1");
    let external = external(&dir);
    let slow = is("queue/rotational") || external;
    let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if !out.iter().any(|d| d.name == name) {
        out.push(Disk { name, slow, external });
    }
}

/// Whether a disk (its real folder in /sys) is one that gets pulled out: USB
/// or a memory card. `removable` alone is not enough: some Synology say 1 of
/// the disks inside, which hang from an `ataN`.
fn external(dir: &Path) -> bool {
    let has = |kind: &str, digits: bool| {
        dir.components().any(|c| c.as_os_str().to_str().and_then(|c| c.strip_prefix(kind)).is_some_and(|n| !digits || !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
    };
    let says = |f: &str, what: &str| std::fs::read_to_string(dir.join(f)).is_ok_and(|t| t.trim() == what);
    has("usb", false) || says("removable", "1") && !has("ata", true) || has("mmcblk", false) && says("device/type", "SD")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uses(op: &str, sources: &[&str], dest: Option<&str>) -> Uses {
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": op, "sources": sources, "dest": dest })).unwrap();
        Uses::of(&spec)
    }

    #[test]
    fn files_in_use_are_waited_for() {
        let copy = uses("copy", &["/v1/films/a"], Some("/v2/bk"));
        // removed only after the copy that reads them, whichever holds the other
        for src in ["/v1/films/a", "/v1/films", "/v1/films/a/b"] {
            assert!(uses("delete", &[src], None).needs(&copy), "{src}");
            assert!(uses("move", &[src], Some("/v3")).needs(&copy), "{src}");
        }
        assert!(!uses("delete", &["/v1/films/ab"], None).needs(&copy));
        // what it is still writing: read, removed or written again only after
        assert!(uses("copy", &["/v2/bk"], Some("/v3")).needs(&copy));
        assert!(uses("copy", &["/v2/bk/a/x"], Some("/v3")).needs(&copy));
        assert!(uses("delete", &["/v2/bk/a"], None).needs(&copy));
        assert!(uses("copy", &["/v3/a"], Some("/v2/bk")).needs(&copy));
        assert!(!uses("copy", &["/v3/b"], Some("/v2/bk")).needs(&copy));
        assert!(!uses("copy", &["/v2/bk/old"], Some("/v3")).needs(&copy));
        // two readers do not get in each other's way
        assert!(!uses("copy", &["/v1/films/a"], Some("/v3")).needs(&copy));
        // a comparison only reads, both folders
        let look = uses("compare", &["/v1/films"], Some("/v2/bk"));
        assert!(look.needs(&copy) && !look.needs(&uses("copy", &["/v1/films/a"], Some("/v3"))));
        assert!(uses("delete", &["/v2/bk/old"], None).needs(&look) && !uses("compare", &["/v2/bk"], Some("/v1/films")).needs(&look));
        // a file is not replaced while it is read
        assert!(uses("copy", &["/v3/a"], Some("/v1/films")).needs(&copy));
        assert!(!uses("copy", &["/v3/n"], Some("/v1/films")).needs(&copy));
        // a copy into a folder being deleted or moved away
        assert!(uses("copy", &["/v3/n"], Some("/v1/films")).needs(&uses("move", &["/v1/films"], Some("/v2"))));
    }

    #[test]
    fn an_extraction_holds_only_its_folder() {
        let x = uses("extract", &["/v1/a.zip"], Some("/v1/down"));
        assert!(uses("copy", &["/v1/down"], Some("/v2")).needs(&x));
        assert!(uses("delete", &["/v1"], None).needs(&x));
        assert!(!uses("delete", &["/v1/down/old"], None).needs(&x));
        assert!(uses("delete", &["/v1/a.zip"], None).needs(&x));
        assert!(x.needs(&uses("copy", &["/v3/down"], Some("/v1"))));
        assert!(x.needs(&uses("copy", &["/v3/a.zip"], Some("/v1"))));
    }

    #[test]
    fn links_are_followed_up_to_what_exists() {
        let dir = std::env::temp_dir().join(format!("synofile-queue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let at = |p: &str| real(vec![dir.join(p)], false).remove(0);
        assert_eq!(at("link/new/sub/f"), at("real/new/sub/f"));
        assert_ne!(at("link"), at("real"));
        // into a folder being copied: a new file at once, one it replaces after
        std::fs::write(dir.join("real/old"), "").unwrap();
        let folder = dir.join("real");
        let backup = uses("copy", &[folder.to_str().unwrap()], Some("/v9"));
        assert!(uses("copy", &["/v8/old"], folder.to_str()).needs(&backup));
        assert!(!uses("copy", &["/v8/fresh"], folder.to_str()).needs(&backup));
        assert!(uses("copy", &["/v8/fresh"], folder.to_str()).needs(&uses("move", &[folder.to_str().unwrap()], Some("/v9"))));
        // a copy into the link writes in the folder
        let (link, real) = (dir.join("link"), dir.join("real/new"));
        assert!(uses("delete", &[real.to_str().unwrap()], None).needs(&uses("copy", &["/v9/new"], link.to_str())));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_disk_of_a_btrfs_counts() {
        let dir = std::env::temp_dir().join(format!("synofile-btrfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["dev/sda1", "dev/sdb1", "dev/sdc1", "fs/one/devices", "fs/two/devices", "fs/features"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        for (fs, d) in [("one", "sda1"), ("one", "sdb1"), ("two", "sdc1")] {
            std::os::unix::fs::symlink(dir.join("dev").join(d), dir.join("fs").join(fs).join("devices").join(d)).unwrap();
        }
        let of = |d: &str| btrfs_members(&dir.join("dev").join(d), &dir.join("fs")).len();
        assert_eq!((of("sda1"), of("sdc1"), of("none")), (2, 1, 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_server_by_name_and_by_address_is_one() {
        assert!(addresses("127.0.0.1").contains(&"net:127.0.0.1".to_string()));
        assert!(addresses("localhost").iter().any(|a| a == "net:127.0.0.1" || a == "net:::1"));
    }

    const TABLE: &str = "17 1 9:0 / / rw - ext4 /dev/md0 rw\n\
        44 17 0:35 /@syno /volume1 rw - btrfs /dev/mapper/cryptvol_1 rw\n\
        46 17 0:36 /@syno /volume2 rw - btrfs /dev/mapper/cachedev_1 rw\n\
        48 17 248:8 / /volume3 rw - ext4 /dev/mapper/cachedev_2 rw\n\
        50 46 0:50 / /volume2/prj rw - ecryptfs /volume2/@prj@ rw\n\
        51 44 0:51 / /volume1/Remote/my\\040nas rw - cifs //NAS/Film rw\n";

    #[test]
    fn places_by_mount() {
        let at = |p: &str| mount_of(Path::new(p), TABLE).unwrap();
        assert_eq!(at("/volume1/Film").source, "/dev/mapper/cryptvol_1");
        assert_eq!(at("/volume10/x").source, "/dev/md0");
        assert!(at("/volume1/Remote/my nas/x").network);
        assert_eq!(place_keys(Path::new("/volume1/Remote/my nas/x"), false, &[], TABLE), ["net:nas"]);
        // the encrypted folder counts as the volume it is on
        assert_eq!(place_keys(Path::new("/volume2/prj/a"), true, &[], TABLE), place_keys(Path::new("/volume2/x"), true, &[], TABLE));
        assert_eq!((host_of("me@box:/srv"), host_of("box:/srv")), ("box", "box"));
    }

    #[test]
    fn disks_that_get_pulled_out() {
        let sys = std::env::temp_dir().join(format!("synofile-sys-{}", std::process::id()));
        let disk = |path: &str, files: &[(&str, &str)]| {
            let dir = sys.join(path);
            std::fs::create_dir_all(dir.join("device")).unwrap();
            files.iter().for_each(|(f, text)| std::fs::write(dir.join(f), text).unwrap());
            external(&dir)
        };
        assert!(disk("pci0/usb2/2-1/host9/block/sdq", &[("removable", "0\n")]));
        // srv03: a disk inside that says it is removable
        assert!(!disk("pci0/ata3/host2/target2:0:0/block/sda", &[("removable", "1\n")]));
        assert!(!disk("pci0/ata1/host0/block/sdd", &[("removable", "0\n")]));
        assert!(disk("pci0/host7/block/sdx", &[("removable", "1\n")]));
        assert!(disk("pci0/mmc0/block/mmcblk0", &[("removable", "0\n"), ("device/type", "SD\n")]));
        assert!(!disk("pci0/mmc1/block/mmcblk1", &[("removable", "0\n"), ("device/type", "MMC\n")]));
        std::fs::remove_dir_all(sys).unwrap();
    }

    #[test]
    fn what_moves_no_data_keeps_nothing_busy() {
        let light = |op: &str, src: &str, dest: &str, verify: bool| {
            let spec: Spec = serde_json::from_value(serde_json::json!({ "op": op, "sources": [src], "dest": dest, "verify": verify })).unwrap();
            at_once(&spec, &spec.sources, spec.dest.as_deref(), TABLE)
        };
        assert!(light("copy", "/volume1/a/f", "/volume1/b", false));
        assert!(light("move", "/volume1/a/f", "/volume1/b", false));
        assert!(!light("copy", "/volume1/a/f", "/volume1/b", true));
        assert!(!light("copy", "/volume1/a/f", "/volume2/b", false));
        // ext4: a move is a rename, a copy is not
        assert!(light("move", "/volume3/a/f", "/volume3/b", false));
        assert!(!light("copy", "/volume3/a/f", "/volume3/b", false));
        assert!(!light("move", "/volume2/prj/f", "/volume2/b", false));
        assert!(light("move", "/:ab/x/f", "/:ab/y", false));
        assert!(!light("copy", "/:ab/x/f", "/:ab/y", false));
        assert!(!light("move", "/:ab/x/f", "/:cd/y", false));
    }
}
