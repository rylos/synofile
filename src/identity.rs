//! DSM users as the kernel knows them, and becoming one.

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: PathBuf,
}

/// Whether this is a development build serving a fake user, which runs
/// everything as whoever started it.
pub fn dev() -> bool {
    cfg!(debug_assertions) && std::env::var_os("SYNOFILE_DEV_USER").is_some()
}

/// Looks `name` up in /etc/passwd and `groups` (/etc/group, already read). DSM user names are
/// case-insensitive; the passwd spelling wins.
pub fn lookup_with(name: &str, groups: &str) -> io::Result<User> {
    if dev() {
        // SAFETY: plain getters
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        return Ok(User { name: name.to_string(), uid, gid, groups: vec![gid], home });
    }
    let passwd = fs::read_to_string("/etc/passwd")?;
    parse(&passwd, groups, name).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("unknown user {name}")))
}

fn parse(passwd: &str, groups: &str, name: &str) -> Option<User> {
    let fields: Vec<&str> = passwd
        .lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .find(|f| f.len() >= 7 && f[0].eq_ignore_ascii_case(name))?;
    let (uid, gid) = (fields[2].parse().ok()?, fields[3].parse().ok()?);
    let mut list = vec![gid];
    for line in groups.lines() {
        let g: Vec<&str> = line.split(':').collect();
        if g.len() >= 4 && g[3].split(',').any(|m| m.eq_ignore_ascii_case(fields[0]))
            && let Ok(id) = g[2].parse()
                && !list.contains(&id) {
                    list.push(id);
                }
    }
    Some(User { name: fields[0].to_string(), uid, gid, groups: list, home: PathBuf::from(fields[5]) })
}

/// The name of a user through the system's lookup (local, domain and LDAP users), else /etc/passwd.
pub fn user_name(uid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 16384];
    // SAFETY: a zeroed passwd and a buffer of the length given, filled by the call
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc == 0 && !out.is_null() && !pw.pw_name.is_null() {
        // SAFETY: a C string inside `buf`, which lives until here
        return Some(unsafe { std::ffi::CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned());
    }
    names("/etc/passwd", uid)
}

/// The name of a group, the same way as `user_name`.
pub fn group_name(gid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 65536];
    // SAFETY: as in user_name
    let mut gr: libc::group = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::group = std::ptr::null_mut();
    let rc = unsafe { libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc == 0 && !out.is_null() && !gr.gr_name.is_null() {
        // SAFETY: as in user_name
        return Some(unsafe { std::ffi::CStr::from_ptr(gr.gr_name) }.to_string_lossy().into_owned());
    }
    names("/etc/group", gid)
}

/// The names behind uids and gids, for the properties dialog.
pub fn names(file: &str, id: u32) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    text.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        (f.len() > 2 && f[2].parse() == Ok(id)).then(|| f[0].to_string())
    })
}

/// Becomes `user` for good: groups, gid, uid, then no capability left but
/// an administrator's (see caps.rs), and none to gain through exec. Safe
/// to call between fork and exec: only raw system calls, no allocation.
pub fn become_user(user: &User) -> io::Result<()> {
    if dev() {
        return Ok(());
    }
    become_raw(user.uid, user.gid, &user.groups)
}

pub fn become_raw(uid: u32, gid: u32, groups: &[u32]) -> io::Result<()> {
    // never root: the capabilities would come back with uid 0, and nobody
    // signs in to SynoFile as root (no allocation here, see above)
    if uid == 0 {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    // SAFETY: system calls with valid arguments
    unsafe {
        if libc::setgroups(groups.len(), groups.as_ptr()) < 0
            || libc::setresgid(gid, gid, gid) < 0
            || libc::setresuid(uid, uid, uid) < 0
        {
            return Err(io::Error::last_os_error());
        }
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    crate::caps::keep_admin()?;
    // SAFETY: plain getters
    if unsafe { libc::getuid() != uid || libc::geteuid() != uid || libc::getegid() != gid } {
        return Err(io::Error::other("identity change did not take"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_users_and_groups() {
        let passwd = "root:x:0:0::/root:/bin/sh\nAlice:x:1026:100:Alice R:/var/services/homes/Alice:/bin/sh\n";
        let groups = "users:x:100:\nadministrators:x:101:admin,alice\nhttp:x:1023:\n";
        let user = parse(passwd, groups, "alice").unwrap();
        assert_eq!(user.name, "Alice");
        assert_eq!((user.uid, user.gid), (1026, 100));
        assert_eq!(user.groups, vec![100, 101]);
        assert_eq!(user.home, PathBuf::from("/var/services/homes/Alice"));
        assert!(parse(passwd, groups, "nobody").is_none());
    }

    #[test]
    fn never_becomes_root() {
        // refused before any system call, so safe to try in a test
        let e = become_raw(0, 0, &[0]).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EPERM));
    }
}
