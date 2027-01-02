//! What the daemon, the worker and the CGI say to each other: JSON, one
//! message per line.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Copy,
    Move,
    Delete,
    /// into a zip archive
    Compress,
    /// an archive into a folder
    Extract,
    /// after a restart: the temporary files of an interrupted job go
    Cleanup,
    /// unfinished copies nobody wants any more go (`Spec::resume`)
    Forget,
    /// folder synchronization: `members`, paths under the one source,
    /// copied into `dest` at the same paths, replacing what is there
    Sync,
    /// one folder against another (`sources[0]` and `dest`): nothing is written
    Compare,
    /// `members` of `dest` get the date of those of the source (as `Sync`)
    Dates,
    /// the permissions of items on an SFTP server (`Spec::mode`)
    Perms,
}

impl Op {
    /// Whether a job cut short may leave temporary files in its destination.
    pub fn leaves_files(self) -> bool {
        !matches!(self, Op::Delete | Op::Perms | Op::Compare | Op::Dates | Op::Forget)
    }
}

/// A change of permissions: only the bits of `mask` change, to those of `bits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mode {
    pub mask: u32,
    pub bits: u32,
    /// all that is in the folders too
    #[serde(default)]
    pub deep: bool,
}

impl Mode {
    /// The mode of an item after the change. Inside a folder (`inner`) the right to execute
    /// goes to folders and to files that some may execute already (chmod's `X`).
    pub fn of(&self, old: u32, dir: bool, inner: bool) -> u32 {
        let mut mask = self.mask & 0o7777;
        if inner && !dir {
            if old & 0o111 == 0 {
                mask &= !(self.bits & 0o111);
            }
            // setuid, setgid and sticky are for the items picked and for folders
            mask &= 0o777;
        }
        (old & 0o7777 & !mask) | (self.bits & mask)
    }
}

/// What to do when the destination already has an item of that name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    #[default]
    Ask,
    Overwrite,
    Skip,
    /// keep both: the new one gets " (1)", " (2)"...
    Rename,
    /// overwrite only when the source is newer
    Newer,
}

/// A job as the worker receives it, real paths only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    pub op: Op,
    pub sources: Vec<PathBuf>,
    #[serde(default)]
    pub dest: Option<PathBuf>,
    #[serde(default)]
    pub conflict: Policy,
    /// the removable disk `dest` was on when the job first ran: a retry writes to no other
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<String>,
    #[serde(default)]
    pub verify: bool,
    /// bytes per second, 0 for no limit
    #[serde(default)]
    pub limit: u64,
    /// delete: the shares whose recycle bin takes the items. When it is not
    /// empty the bin was asked for, and an item none of them takes is an
    /// error, never a deletion for good
    #[serde(default)]
    pub recycle: Vec<RecycleRoot>,
    /// it or en, for the messages
    #[serde(default)]
    pub lang: String,
    /// compress: the archive's file name; its extension says the format
    #[serde(default)]
    pub name: Option<String>,
    /// compress: store (zip only), fast, normal or best (not zip)
    #[serde(default)]
    pub level: Option<String>,
    /// extract: into a new folder named after the archive
    #[serde(default)]
    pub into_folder: bool,
    /// extract: the archive's password
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// extract: only these items (paths inside the archive), each into dest;
    /// sync: the paths under the source to copy
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    /// sync: for each of `members`, both sides as the comparison saw them;
    /// an item that changed since is skipped, never copied over.
    /// delete: for each of `sources`, as `src`, what it was: one that changed stays
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expect: Vec<Expect>,
    /// sync: where each of `members` goes under `dest`, when not at the same
    /// path (names the destination does not take).
    /// copy and move: the name each of `sources` gets in `dest` (an undo gives the own one back)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub into: Vec<String>,
    /// perms: what changes
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// compare: the files of one size are read
    #[serde(default)]
    pub contents: bool,
    /// unfinished copies this job may go on with (`partial`); for `Forget`, the ones to remove
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume: Vec<super::partial::Record>,
    /// every unfinished copy there is: not to be written over nor cleaned up
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep: Vec<PathBuf>,
    /// the remote connections the paths name (`/:<id>/…`), secrets included
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<crate::remote::Conn>,
    /// copy and move, a second try of what failed: each item with the place
    /// it was going to, instead of `sources` into `dest`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<Pair>,
    /// with `pairs`: the items of the first try. A move removes their
    /// folders once they are empty
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<PathBuf>,
}

/// An item that failed and where it was going.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pair {
    pub src: PathBuf,
    pub dst: PathBuf,
    /// a move that copied it and could not delete the original: only that is
    /// left to do. The original's size and date when it was copied
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied: Option<Seen>,
}

/// What a file of a transfer has come to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileState {
    Waiting,
    Running,
    Done,
    /// taken out by the user before its turn
    Skipped,
    /// left out because its name was there already
    Exists,
    Failed,
}

/// A change in the list of the files: the row, its state, why it failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowChange {
    pub i: u32,
    pub s: FileState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub msg: String,
    /// the name it got, when the destination did not take its own
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to: String,
}

/// An item picked that landed under another name, for the undo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    pub src: String,
    pub to: String,
    /// nothing had that name before
    pub fresh: bool,
}

impl Spec {
    /// The spec as the journal keeps it on disk: no archive password and no
    /// secrets of the connections, which come back from the connection
    /// store (`remote::with_secrets`) when the job is run again.
    pub fn without_secrets(&self) -> Spec {
        let mut spec = self.clone();
        spec.password = None;
        for c in &mut spec.remotes {
            c.password.clear();
            c.ssh_key.clear();
        }
        spec
    }
}

/// Size and date of an item as a comparison saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub size: u64,
    pub mtime: i64,
}

/// A synchronized item's two sides when compared: None where it was missing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expect {
    #[serde(default)]
    pub src: Option<Seen>,
    #[serde(default)]
    pub dst: Option<Seen>,
}

/// The message of a job that failed for want of the archive's password.
pub const NEED_PASSWORD: &str = "need_password";

/// A share with DSM's recycle bin enabled: its name for synorecycle, and
/// its folder ("homes" for a personal home).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecycleRoot {
    pub name: String,
    pub path: PathBuf,
}

/// Worker to daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Event {
    Progress(Progress),
    Conflict(ConflictInfo),
    Error { path: String, msg: String },
    /// files found, in the order they will be copied (name and size), and
    /// how many are past the end of the list
    Files { rows: Vec<(String, u64)>, more: u64 },
    Rows { set: Vec<RowChange> },
    /// an item that can be tried again
    Again(Pair),
    Landed(Landed),
    /// the destination is on this disk, which gets pulled out
    Disk { id: String },
    /// a large copy begins, or goes on from the blocks it has
    Partial(super::partial::Record),
    /// one more block of it is written
    Block { part: PathBuf, sum: String },
    /// it is finished, or gone
    Whole { part: PathBuf },
    /// what a comparison found (`compare::Compared::json`)
    Compared { found: serde_json::Value },
    Done { status: Status, msg: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Progress {
    /// scan, copy, verify, delete, cleanup
    pub phase: String,
    pub paused: bool,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub files_total: u64,
    pub files_done: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub errors: u64,
    /// the item in flight, relative to the source folder
    pub current: String,
    pub current_size: u64,
    pub current_done: u64,
    /// clone (reflink), copy, rename, recycle, delete
    pub method: String,
    /// files moved by renaming or cloned: done without moving data
    pub instant: u64,
    pub scanning: bool,
    /// bytes read back by the verification
    pub verify_bytes: u64,
    /// with verification, bytes counted as done that will never be read back (skipped, moved
    /// by renaming, or of a file that failed): the work left is the rest
    #[serde(default)]
    pub verify_skip: u64,
    /// bytes counted as done without moving data (skipped, moved by
    /// renaming, cloned): the bar takes them, the speed does not
    #[serde(default)]
    pub bytes_free: u64,
    /// a moment with no data to count: "flush", the last writes reaching the disk
    #[serde(default)]
    pub step: String,
    /// the volume is filling up: bytes still to write, bytes free
    #[serde(default)]
    pub short: Option<(u64, u64)>,
    /// items that got another name, one the destination takes
    #[serde(default)]
    pub adapted: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Side {
    pub size: u64,
    pub mtime: i64,
    pub dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictInfo {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub source: Side,
    pub target: Side,
    /// the name "keep both" would use
    pub rename_to: String,
}

/// Daemon to worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "c", rename_all = "lowercase")]
pub enum Command {
    Pause,
    Resume,
    Cancel,
    Limit { bps: u64 },
    Answer { id: u64, action: Policy, all: bool },
    /// for the names already there from now on
    Policy { policy: Policy },
    /// a file of the list taken out, or put back, before its turn
    Skip { i: u32, skip: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_spec_keeps_no_secrets() {
        let conn = crate::remote::Conn {
            id: "ab12".into(),
            kind: crate::remote::Kind::Sftp,
            host: "server".into(),
            user: "marco".into(),
            host_key: "ssh-ed25519 AAAA".into(),
            password: "conn-pässword".into(),
            ssh_key: "-----BEGIN OPENSSH PRIVATE KEY-----secret".into(),
            ..Default::default()
        };
        let spec = Spec {
            op: Op::Extract,
            sources: vec![PathBuf::from("/volume1/a.rar")],
            dest: Some(PathBuf::from("/:ab12/x")),
            conflict: Policy::Ask,
            verify: false,
            limit: 0,
            recycle: Vec::new(),
            lang: "it".into(),
            name: None,
            level: None,
            into_folder: false,
            password: Some("archive-secret".into()),
            members: Vec::new(),
            expect: Vec::new(),
            into: Vec::new(),
            mode: None,
            contents: false,
            resume: Vec::new(),
            keep: Vec::new(),
            disk: None,
            remotes: vec![conn],
            pairs: Vec::new(),
            roots: Vec::new(),
        };
        let clean = spec.without_secrets();
        let text = serde_json::to_string(&clean).unwrap();
        for secret in ["conn-pässword", "secret", "PRIVATE KEY", "archive-secret"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        // what is not secret stays, so the job can run again
        assert_eq!(clean.remotes[0].host_key, "ssh-ed25519 AAAA");
        assert_eq!(clean.remotes[0].id, "ab12");
        assert_eq!(clean.sources, spec.sources);
        // the original is untouched
        assert_eq!(spec.password.as_deref(), Some("archive-secret"));
    }
}
