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

type Names = std::collections::BTreeMap<u32, String>;

/// The names of users and groups. Those of /etc/passwd and /etc/group first; the others
/// (domain and LDAP users, which a static binary cannot look up itself) through DSM's `id`,
/// once per user: its answer also names the user's groups, which covers the groups of most
/// files. What stays unknown is its number.
pub fn resolve(uids: impl IntoIterator<Item = u32>, gids: impl IntoIterator<Item = u32>) -> (Names, Names) {
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let group = fs::read_to_string("/etc/group").unwrap_or_default();
    let from_file = |text: &str, id: u32| {
        text.lines().find_map(|line| {
            let f: Vec<&str> = line.split(':').collect();
            (f.len() > 2 && f[2].parse() == Ok(id)).then(|| f[0].to_string())
        })
    };
    let (mut users, mut groups) = (Names::new(), Names::new());
    let mut learnt = Names::new();
    for uid in uids {
        if users.contains_key(&uid) {
            continue;
        }
        let name = from_file(&passwd, uid).or_else(|| {
            let (name, gs) = ask_id(uid)?;
            learnt.extend(gs);
            Some(name)
        });
        users.insert(uid, name.unwrap_or_else(|| uid.to_string()));
    }
    for gid in gids {
        groups.entry(gid).or_insert_with(|| from_file(&group, gid).or_else(|| learnt.get(&gid).cloned()).unwrap_or_else(|| gid.to_string()));
    }
    (users, groups)
}

/// `id <uid>`: the user's name and its groups.
fn ask_id(uid: u32) -> Option<(String, Vec<(u32, String)>)> {
    let out = std::process::Command::new("/usr/bin/id").arg(uid.to_string()).stderr(std::process::Stdio::null()).output().ok()?;
    out.status.success().then(|| parse_id(&String::from_utf8_lossy(&out.stdout)))?
}

/// "uid=N(name) gid=N(name) groups=N(name),N(name)…"; names may hold spaces and commas
/// ("Domain Users"), so the fields are found by their own markers.
fn parse_id(text: &str) -> Option<(String, Vec<(u32, String)>)> {
    let pair = |s: &str| -> Option<(u32, String)> {
        let (n, rest) = s.split_once('(')?;
        Some((n.trim().parse().ok()?, rest.strip_suffix(')')?.to_string()))
    };
    let (u, rest) = text.trim().strip_prefix("uid=")?.split_once(" gid=")?;
    let (_, name) = pair(u)?;
    let (g, rest) = rest.split_once(" groups=").unwrap_or((rest, ""));
    let mut groups: Vec<(u32, String)> = pair(g).into_iter().collect();
    // "),N(": the end of one group and the start of the next
    let mut items: Vec<String> = rest.split("),").map(|i| format!("{i})")).collect();
    if let Some(last) = items.last_mut() {
        last.pop();
    }
    groups.extend(items.iter().filter_map(|i| pair(i)));
    Some((name, groups))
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
    fn reads_id() {
        let text = "uid=2069891139(LIFTINGITALIA\\gm) gid=2069889537(LIFTINGITALIA\\Domain Users) groups=2069889537(LIFTINGITALIA\\Domain Users),2069890141(UFF.PRO),7(a,b)\n";
        let (name, groups) = parse_id(text).unwrap();
        assert_eq!(name, "LIFTINGITALIA\\gm");
        let ids: Vec<u32> = groups.iter().map(|g| g.0).collect();
        assert_eq!(ids, vec![2069889537, 2069889537, 2069890141, 7]);
        assert_eq!(groups[1].1, "LIFTINGITALIA\\Domain Users");
        assert_eq!(groups[3].1, "a,b");
        assert_eq!(parse_id("uid=5(x) gid=6(y)").unwrap().1, vec![(6, "y".to_string())]);
    }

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
