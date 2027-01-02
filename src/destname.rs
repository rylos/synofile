//! Names a destination does not take. Drives formatted for Windows (FAT, exFAT, NTFS) and
//! Windows shares refuse `\ : * ? " < > |` and control characters, and drop a dot or a space
//! at the end: a copy from the NAS to one of them lands under a name they take. The same
//! rule in ryfile, rynas and SynoFile; `ui/js/destname.js` has it for the uploads.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::cgi::ApiError;
use crate::remote::{Conn, Kind};

const REFUSED: [char; 8] = ['\\', ':', '*', '?', '"', '<', '>', '|'];

/// The longest name, in bytes.
const LONGEST: usize = 255;

/// Whether the file system or the server of `dir` refuses the names of Windows.
pub fn refuses(dir: &Path, conns: &[Conn]) -> bool {
    match crate::remote::split_path(dir) {
        Some((id, _)) => conns.iter().any(|c| c.id == id && c.kind == Kind::Smb),
        None => crate::jobs::fs_kind(dir).is_some_and(|k| windows_fs(&k)),
    }
}

fn windows_fs(kind: &str) -> bool {
    matches!(kind, "vfat" | "msdos" | "exfat" | "ntfs" | "ntfs3" | "fuseblk")
}

/// Whether two places are one file system or one server: a name that is there stays as it is.
pub fn same_place(a: &Path, b: &Path) -> bool {
    match (crate::remote::split_path(a), crate::remote::split_path(b)) {
        (Some(a), Some(b)) => a.0 == b.0,
        (None, None) => std::fs::metadata(a).ok().zip(std::fs::metadata(b).ok()).is_some_and(|(a, b)| a.dev() == b.dev()),
        _ => false,
    }
}

/// The name such a place takes for `name`.
pub fn fit(name: &str) -> Cow<'_, str> {
    let bad = |c: char| REFUSED.contains(&c) || (c as u32) < 0x20;
    if !name.contains(bad) && !name.ends_with([' ', '.']) && !name.is_empty() {
        return Cow::Borrowed(name);
    }
    let mut s: String = name.trim_end_matches(' ').chars().map(|c| if bad(c) { '_' } else { c }).collect();
    if s.ends_with('.') {
        s.pop();
        s.push('_');
    }
    if s.is_empty() {
        s.push('_');
    }
    Cow::Owned(s)
}

/// The items of one folder that need another name, each with it. Two never get the same one,
/// nor that of an item which keeps its own (upper and lower case are alike there): the later
/// by name becomes "name (2)". Only the folder decides, not the destination, so that a second
/// copy finds the names of the first.
pub fn fit_all<'a>(names: impl Iterator<Item = &'a str> + Clone) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut changed: Vec<&str> = names.clone().filter(|n| matches!(fit(n), Cow::Owned(_))).collect();
    if changed.is_empty() {
        return out;
    }
    changed.sort_unstable();
    let mut taken: HashSet<String> = names.filter(|n| matches!(fit(n), Cow::Borrowed(_))).map(str::to_lowercase).collect();
    for n in changed {
        let first = fit(n).into_owned();
        let mut to = first.clone();
        let mut i = 2;
        while !taken.insert(to.to_lowercase()) {
            to = numbered(&first, i);
            i += 1;
        }
        out.insert(n.to_string(), to);
    }
    out
}

/// "name (2).ext", the name cut where it would get too long.
fn numbered(name: &str, n: u32) -> String {
    let (stem, ext) = split_ext(name);
    let tail = format!(" ({n}){ext}");
    let mut end = stem.len().min(LONGEST.saturating_sub(tail.len()));
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{tail}", &stem[..end])
}

/// "archive.tar.gz" → ("archive", ".tar.gz"); "photo.jpg" → ("photo", ".jpg").
fn split_ext(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for double in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz4", ".tar.lzma"] {
        if lower.ends_with(double) && name.len() > double.len() {
            return name.split_at(name.len() - double.len());
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// A name typed by the user for a place that refuses those of Windows: never changed by
/// itself, refused with why.
pub fn check(name: &str) -> Result<(), ApiError> {
    if fit(name) == name {
        return Ok(());
    }
    Err(ApiError::bad_request(if name.contains(REFUSED) {
        t!("il nome non può contenere \\ : * ? \" < > |", "the name cannot contain \\ : * ? \" < > |")
    } else {
        t!("il nome non può finire con un punto o uno spazio, né contenere caratteri di controllo", "the name cannot end with a dot or a space, nor hold control characters")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_fitted() {
        for (from, to) in [
            ("film 02:11.mkv", "film 02_11.mkv"),
            ("cosa?", "cosa_"),
            ("a\"b<c>d|e*f\\g", "a_b_c_d_e_f_g"),
            ("fine.", "fine_"),
            ("fine..", "fine._"),
            ("a ", "a"),
            ("a. ", "a_"),
            ("  ", "_"),
            ("a\tb\u{1}", "a_b_"),
            (".nascosto", ".nascosto"),
            ("perché no", "perché no"),
            ("CON", "CON"),
        ] {
            assert_eq!(fit(from), to, "{from:?}");
            assert_eq!(fit(to), to, "a fitted name stays");
        }
    }

    #[test]
    fn two_names_never_become_one() {
        let all = |v: &[&str]| fit_all(v.iter().copied());
        let m = all(&["a:b.txt", "a?b.txt", "a_b.txt", "z"]);
        assert_eq!((m["a:b.txt"].as_str(), m["a?b.txt"].as_str(), m.len()), ("a_b (2).txt", "a_b (3).txt", 2));
        assert_eq!(m, all(&["z", "a_b.txt", "a?b.txt", "a:b.txt"]), "in any order");
        // upper and lower case are alike there
        let m = all(&["A:b", "a?B"]);
        assert_eq!((m["A:b"].as_str(), m["a?B"].as_str()), ("A_b", "a_B (2)"));
        // a name that was numbered already
        let m = all(&["a:b", "a_b", "a_b (2)"]);
        assert_eq!(m["a:b"], "a_b (3)");
        assert!(all(&["a", "b"]).is_empty());
    }

    #[test]
    fn a_numbered_name_is_not_too_long() {
        let long = format!("{}?.txt", "è".repeat(125));
        let other = long.replace('?', "_");
        assert_eq!(long.len(), 255);
        let m = fit_all([long.as_str(), other.as_str()].into_iter());
        assert!(m[&long].len() <= 255 && m[&long].ends_with("è (2).txt"), "{}", m[&long]);
    }

    #[test]
    fn the_file_systems_of_windows() {
        assert!(windows_fs("exfat") && windows_fs("fuseblk"));
        assert!(!windows_fs("ext4") && !windows_fs("fuse.sshfs") && !windows_fs("hfsplus"));
    }
}
