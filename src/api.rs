//! The routes behind ui/api.cgi.
//!
//! Every request starts as the package user: DSM's login is checked, then
//! the transfer daemon and the preferences are reached as the package. Any
//! route that touches the shared folders first becomes the DSM user, so
//! the kernel decides what that user may read and change.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::archive;
use crate::cgi::{self, ApiError, Request};
use crate::identity::{self, User};
use crate::jobs::daemon;
use crate::jobs::protocol::{Op, Policy, RecycleRoot, Spec};
use crate::shares::{self, Share};
use crate::{auth, fsops, space, transfer};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The interface build the package ships (build.sh), none in development.
pub const ASSET: Option<&str> = option_env!("SYNOFILE_ASSET");

pub fn serve() -> io::Result<()> {
    let req = Request::from_env();
    crate::lang::set(req.param("lang").unwrap_or("it"));
    let mut out = io::BufWriter::with_capacity(256 * 1024, io::stdout().lock());
    let result = route(&req, &mut out);
    cgi::discard_unread(req.length);
    if let Err(err) = result {
        cgi::error(&mut out, &err)?;
    }
    out.flush()
}

fn method(req: &Request, want: &str) -> Result<(), ApiError> {
    if req.method == want { Ok(()) } else { Err(ApiError::new(405, format!("use {want}"))) }
}

fn route(req: &Request, out: &mut impl Write) -> Result<(), ApiError> {
    if req.route == "health" {
        // no login: tells whether setup ran and the daemon is up
        let daemon = daemon::call(&json!({"cmd": "ping"})).ok();
        let on_file = std::env::current_exe().is_ok_and(|exe| crate::caps::on_file(&exe));
        cgi::json(out, 200, &json!({ "version": VERSION, "capabilities": crate::caps::effective(), "on_file": on_file, "daemon": daemon }))?;
        return Ok(());
    }
    let (name, groups) = auth::require_admin(req)?;
    let user = identity::lookup_with(&name, &groups)?;

    match req.route.as_str() {
        // ---- as the package user, which owns the daemon's socket, the
        // preferences and the connections: no capability needed ----
        "whoami" => {
            let me = whoami(&user);
            package_only()?;
            reply(out, &me)
        }
        "prefs" => {
            package_only()?;
            prefs(req, out, &user)
        }
        r if r == "conns" || r.starts_with("conns/") => {
            package_only()?;
            crate::remote::api::conns(req, out, &user.name)
        }
        "jobs" => {
            package_only()?;
            let since: u64 = req.param("since").and_then(|s| s.parse().ok()).unwrap_or(0);
            let answer = ask_daemon(&json!({ "cmd": "list", "user": user.name, "since": since }))?;
            reply(out, &answer)
        }
        "jobs/new" => {
            method(req, "POST")?;
            let body: NewJob = req.json()?;
            let shares = shares::all(&user);
            let remote = body.sources.iter().chain(&body.dest).any(|p| crate::remote::split(p).is_some());
            let conns = if remote { load_conns(&user) } else { Vec::new() };
            package_only()?;
            let spec = job_spec(&shares, &conns, &user.name, &body)?;
            let info = daemon::Info { sources: body.sources.clone(), dest: body.dest.clone(), permanent: body.permanent, again: None };
            let answer = ask_daemon(&json!({ "cmd": "submit", "user": user, "spec": spec, "info": info, "lang": crate::lang::code() }))?;
            reply(out, &answer)
        }
        "jobs/files" => {
            package_only()?;
            let id: u64 = req.param("id").and_then(|s| s.parse().ok()).unwrap_or(0);
            let since: u64 = req.param("since").and_then(|s| s.parse().ok()).unwrap_or(0);
            reply(out, &ask_daemon(&json!({ "cmd": "files", "user": user.name, "id": id, "since": since, "lang": crate::lang::code() }))?)
        }
        "jobs/found" => {
            package_only()?;
            let id: u64 = req.param("id").and_then(|s| s.parse().ok()).unwrap_or(0);
            reply(out, &ask_daemon(&json!({ "cmd": "found", "user": user.name, "id": id, "lang": crate::lang::code() }))?)
        }
        "jobs/busy" => {
            // before a disk is ejected: whether anybody's transfer still works on it
            method(req, "POST")?;
            let names: Vec<String> = req.json()?;
            let dirs: Vec<PathBuf> = shares::all(&user).into_iter().filter(|s| names.contains(&s.name)).map(|s| s.path).collect();
            package_only()?;
            reply(out, &ask_daemon(&json!({ "cmd": "busy", "dirs": dirs }))?)
        }
        "jobs/control" => {
            method(req, "POST")?;
            package_only()?;
            let mut body: Value = req.json()?;
            body["cmd"] = json!("control");
            body["user"] = json!(user.name);
            body["lang"] = json!(crate::lang::code());
            reply(out, &ask_daemon(&body)?)
        }
        "init" => {
            // what the interface needs to start, in one request: the
            // package's part first, then the shares as the user sees them
            let me = whoami(&user);
            let prefs = read_prefs(&user);
            let conns = crate::remote::api::list(&user.name);
            let shares = shares::all(&user);
            become_user(&user)?;
            reply(out, &json!({ "whoami": me, "prefs": prefs, "shares": shares_info(&user, &shares), "conns": conns }))
        }
        _ => {
            let shares = shares::all(&user);
            // read as the package, which owns them, and only when needed
            let conns = if crate::remote::api::wants_conns(req) { load_conns(&user) } else { Vec::new() };
            become_user(&user)?;
            if let Some(result) = crate::remote::api::serve(req, out, &conns) {
                return result;
            }
            as_user(req, out, &user, &shares, &conns)
        }
    }
}

/// The user's remote connections, with the SSH key of those that use it.
/// An SFTP server's key is pinned by `conns/save`, `conns/test` and the
/// daemon, which run without capabilities, never here.
fn load_conns(user: &User) -> Vec<crate::remote::Conn> {
    crate::remote::load(&user.name).into_iter().map(|c| crate::remote::api::with_key(&user.name, c)).collect()
}

/// Drops the capabilities a route run as the package does not need, so
/// nothing it parses (requests, servers' answers) runs with them.
fn package_only() -> Result<(), ApiError> {
    crate::caps::clear().map_err(|e| ApiError::new(500, format!("cannot drop capabilities: {e}")))
}

/// Becomes the DSM user for good, before touching the shared folders.
fn become_user(user: &User) -> Result<(), ApiError> {
    identity::become_user(user).map_err(|e| ApiError::new(500, format!("cannot become {}: {e}", user.name)))?;
    if !identity::dev() && !crate::caps::only_admin() {
        return Err(ApiError::new(500, "capabilities still held after dropping to the user"));
    }
    Ok(())
}

fn whoami(user: &User) -> Value {
    let daemon = daemon::call(&json!({"cmd": "ping"})).ok();
    let setup = crate::caps::effective() || identity::dev();
    json!({ "user": user.name, "version": VERSION, "asset": ASSET, "setup": setup, "daemon": daemon.is_some() })
}

/// The shared folders with their space and what the user may do there:
/// run as the user.
fn shares_info(user: &User, shares: &[Share]) -> Value {
    let list: Vec<Value> = shares
        .iter()
        .map(|s| {
            let (free, total) = fsops::space(&s.path).unwrap_or((0, 0));
            let mut v = serde_json::to_value(s).unwrap_or_default();
            v["free"] = json!(free);
            v["total"] = json!(total);
            v["readable"] = json!(fsops::access(&s.path, libc::R_OK | libc::X_OK));
            v["writable"] = json!(fsops::access(&s.path, libc::W_OK | libc::X_OK));
            v
        })
        .collect();
    json!({ "shares": list, "user": user.name, "volumes": shares::volume_names(), "hostname": hostname() })
}

/// `rel` ("Foto/2024/Mare") below `dir`, each part a valid name.
fn nested(dir: &Path, rel: &str) -> Result<PathBuf, ApiError> {
    let mut path = dir.to_path_buf();
    let strict = crate::destname::refuses(dir, &[]);
    for part in rel.split('/') {
        shares::valid_name(part)?;
        if strict {
            crate::destname::check(part)?;
        }
        path.push(part);
    }
    Ok(path)
}

/// A name to be made in `dir`.
fn new_name(dir: &Path, name: &str) -> Result<(), ApiError> {
    shares::valid_name(name)?;
    if crate::destname::refuses(dir, &[]) { crate::destname::check(name) } else { Ok(()) }
}

/// The NAS's own name: an address typed with it is a shared folder.
fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: a buffer and its length
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn reply(out: &mut impl Write, value: &impl serde::Serialize) -> Result<(), ApiError> {
    cgi::json(out, 200, value)?;
    Ok(())
}

fn ask_daemon(request: &Value) -> Result<Value, ApiError> {
    let answer = daemon::call(request).map_err(|_| {
        ApiError::new(503, t!("il servizio dei trasferimenti non è attivo: avvia SynoFile dal Centro pacchetti", "the transfer service is not running: start SynoFile from Package Center"))
    })?;
    match answer.get("error").and_then(Value::as_str) {
        Some(e) => Err(ApiError::bad_request(e)),
        None => Ok(answer),
    }
}

#[derive(Deserialize)]
struct NewJob {
    op: Op,
    sources: Vec<String>,
    #[serde(default)]
    dest: Option<String>,
    #[serde(default)]
    conflict: Policy,
    #[serde(default)]
    verify: bool,
    #[serde(default)]
    limit: u64,
    #[serde(default)]
    permanent: bool,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    into_folder: bool,
    #[serde(default)]
    password: Option<String>,
    /// extract: only these items (paths inside the archive), each into dest
    #[serde(default)]
    members: Vec<String>,
    /// sync: each member's two sides as compared
    #[serde(default)]
    expect: Vec<crate::jobs::protocol::Expect>,
    /// sync: each member's path in dest, when the names differ
    #[serde(default)]
    into: Vec<String>,
    /// perms: what changes
    #[serde(default)]
    mode: Option<crate::jobs::protocol::Mode>,
    /// compare: the files of one size are read
    #[serde(default)]
    contents: bool,
}

fn job_spec(shares: &[Share], conns: &[crate::remote::Conn], user: &str, body: &NewJob) -> Result<Spec, ApiError> {
    if body.sources.is_empty() {
        return Err(ApiError::bad_request(t!("nessun elemento selezionato", "nothing selected")));
    }
    if matches!(body.op, Op::Cleanup | Op::Forget) {
        return Err(ApiError::bad_request("invalid operation"));
    }
    let mut sources = Vec::new();
    let mut recycle = Vec::new();
    let mut remotes: Vec<crate::remote::Conn> = Vec::new();
    // a remote path stays as it is, the worker connects: (path, whether it
    // is the server or one of its shares)
    let mut remote_path = |vpath: &str| -> Option<Result<(PathBuf, bool), ApiError>> {
        let split = crate::remote::split(vpath)?;
        Some(split.and_then(|(id, parts)| {
            let conn = conns.iter().find(|c| c.id == id).ok_or_else(|| ApiError::not_found(t!("connessione inesistente: è stata eliminata?", "no such connection: was it deleted?")))?;
            let top = parts.is_empty() || (conn.kind == crate::remote::Kind::Smb && parts.len() == 1);
            if !remotes.iter().any(|c| c.id == id) {
                remotes.push(crate::remote::api::with_key(user, conn.clone()));
            }
            Ok((crate::remote::join(&id, &parts), top))
        }))
    };
    // the jobs on two folders, whole shared folders too
    let two = matches!(body.op, Op::Sync | Op::Compare | Op::Dates);
    if two {
        if body.sources.len() != 1 || (body.op != Op::Compare && body.members.is_empty()) || !(body.into.is_empty() || body.into.len() == body.members.len()) {
            return Err(ApiError::bad_request(t!("sincronizzazione non valida", "invalid synchronization")));
        }
        if body.sources.iter().chain(&body.dest).all(|p| crate::remote::split(p).is_some()) {
            return Err(ApiError::bad_request(t!("si sincronizza con un server una cartella del NAS, non due server tra loro", "a folder of the NAS is synchronized with a server, not two servers with each other")));
        }
    }
    if body.op == Op::Perms {
        // on the NAS a chmod would throw away the item's Windows permissions (ACL)
        let sftp = |p: &String| crate::remote::split(p).and_then(Result::ok).is_some_and(|(id, _)| conns.iter().any(|c| c.id == id && c.kind == crate::remote::Kind::Sftp));
        if !body.sources.iter().all(sftp) {
            return Err(ApiError::bad_request(t!("i permessi si cambiano solo sui server SFTP", "permissions are changed on SFTP servers only")));
        }
        if !body.mode.is_some_and(|m| m.mask != 0 && m.mask <= 0o7777 && m.bits & !m.mask == 0) {
            return Err(ApiError::bad_request("invalid mode"));
        }
    }
    let mut exact = body.op == Op::Perms && !body.mode.is_some_and(|m| m.deep);
    if matches!(body.op, Op::Copy | Op::Move) && !body.into.is_empty() {
        if body.into.len() != body.sources.len() {
            return Err(ApiError::bad_request("invalid names"));
        }
        body.into.iter().try_for_each(|n| shares::valid_name(n))?;
        exact = true;
    }
    if body.op == Op::Delete && !body.expect.is_empty() {
        if body.expect.len() != body.sources.len() {
            return Err(ApiError::bad_request("invalid check"));
        }
        exact = true;
    }
    // one side reads all the sources: the NAS, or one server (a path of another side would
    // be read as a path of the first one's)
    let side = |p: &String| crate::remote::split(p).map(|r| r.ok().map(|(id, _)| id));
    if body.sources.iter().any(|p| side(p) != side(&body.sources[0])) {
        return Err(ApiError::bad_request(t!("gli elementi di un'operazione stanno tutti sul NAS o tutti su un server", "the items of one job are all on the NAS or all on one server")));
    }
    if matches!(body.op, Op::Compress | Op::Extract) && body.sources.iter().chain(&body.dest).any(|p| crate::remote::split(p).is_some()) {
        return Err(ApiError::bad_request(t!("archivi: copia prima i file sul NAS", "archives: copy the files to the NAS first")));
    }
    for vpath in &body.sources {
        if let Some(found) = remote_path(vpath) {
            let (path, top) = found?;
            if top && !(two && crate::remote::split(vpath).is_some_and(|r| r.is_ok_and(|(_, parts)| !parts.is_empty()))) {
                return Err(ApiError::bad_request(t!("una cartella condivisa non si copia, sposta o elimina da qui", "a shared folder cannot be copied, moved or deleted from here")));
            }
            sources.push(path);
            continue;
        }
        let r = shares::resolve(shares, vpath)?;
        // a synchronization reads a whole shared folder, it does not move it
        if r.is_root() && !two {
            return Err(ApiError::bad_request(t!("una cartella condivisa non si copia, sposta o elimina da qui", "a shared folder cannot be copied, moved or deleted from here")));
        }
        if body.op == Op::Delete && !body.permanent && r.share.recycle {
            // a personal home is a folder of the homes share for DSM's recycle bin
            let root = match shares.iter().find(|s| s.name == "homes").filter(|_| r.share.home) {
                Some(homes) => RecycleRoot { name: homes.name.clone(), path: homes.path.clone() },
                None => RecycleRoot { name: r.share.name.clone(), path: r.share.path.clone() },
            };
            if !recycle.iter().any(|x: &RecycleRoot| x.name == root.name) {
                recycle.push(root);
            }
        }
        sources.push(r.real);
    }
    // a folder and things inside it (search results) would be done twice
    // (not where each has something of its own: its permissions, its new name, its check)
    let sources = if exact { sources } else { crate::fsops::outermost(sources, crate::remote::split(&body.sources[0]).is_none()) };
    let dest = match (&body.dest, body.op) {
        (_, Op::Delete | Op::Perms) => None,
        (Some(d), _) if crate::remote::split(d).is_some() => {
            let (path, _) = remote_path(d).unwrap()?;
            if crate::remote::split(d).is_some_and(|r| r.is_ok_and(|(_, parts)| parts.is_empty())) {
                return Err(ApiError::bad_request(t!("scegli una cartella condivisa del server", "choose a shared folder of the server")));
            }
            Some(path)
        }
        (Some(d), _) => Some(shares::resolve(shares, d)?.real),
        (None, _) => return Err(ApiError::bad_request(t!("manca la destinazione", "no destination"))),
    };
    if let Some(name) = &body.name {
        shares::valid_name(name)?;
    }
    if two
        && let Some(d) = &dest
        && (d.starts_with(&sources[0]) || sources[0].starts_with(d))
    {
        return Err(ApiError::bad_request(t!("una cartella non si sincronizza con una che contiene o che sta dentro di lei", "a folder is not synchronized with one inside it or holding it")));
    }
    // a synchronization puts what it replaces into the destination's recycle bin
    if body.op == Op::Sync
        && let Some(d) = &body.dest
        && crate::remote::split(d).is_none()
    {
        let r = shares::resolve(shares, d)?;
        if r.share.recycle {
            let root = match shares.iter().find(|s| s.name == "homes").filter(|_| r.share.home) {
                Some(homes) => RecycleRoot { name: homes.name.clone(), path: homes.path.clone() },
                None => RecycleRoot { name: r.share.name.clone(), path: r.share.path.clone() },
            };
            recycle.push(root);
        }
    }
    if body.op == Op::Extract && sources.len() != 1 {
        return Err(ApiError::bad_request(t!("si estrae un archivio alla volta", "one archive at a time")));
    }
    Ok(Spec {
        op: body.op,
        sources,
        dest,
        conflict: body.conflict,
        verify: body.verify,
        limit: body.limit,
        recycle,
        lang: crate::lang::code().into(),
        name: body.name.clone(),
        level: body.level.clone(),
        into_folder: body.into_folder,
        password: body.password.clone(),
        members: body.members.iter().map(|m| valid_member(m)).collect::<Result<_, _>>()?,
        expect: body.expect.clone(),
        into: body.into.iter().map(|m| valid_member(m)).collect::<Result<_, _>>()?,
        mode: body.mode,
        contents: body.contents,
        resume: Vec::new(),
        keep: Vec::new(),
        disk: None,
        remotes,
        pairs: Vec::new(),
        roots: Vec::new(),
    })
}

/// A path inside an archive, as the client sends it: plain components only.
fn valid_member(m: &str) -> Result<String, ApiError> {
    let parts: Vec<&str> = m.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|p| *p == "." || *p == ".." || p.contains('\0')) {
        return Err(ApiError::bad_request("invalid path"));
    }
    Ok(parts.join("/"))
}

/// A path that goes inside an archive file: the archive, the path inside
/// it, and what the archive holds.
fn in_archive(real: &std::path::Path) -> Result<Option<(PathBuf, String, Vec<archive::Member>)>, ApiError> {
    match archive::locate(real) {
        Some((file, inner)) => {
            let members = archive::members(&file)?;
            Ok(Some((file, inner, members)))
        }
        None => Ok(None),
    }
}

/// One file out of an archive, to show or to download.
fn send_member(out: &mut impl Write, real: &std::path::Path, inline: bool) -> Result<bool, ApiError> {
    let Some((file, inner, members)) = in_archive(real)? else { return Ok(false) };
    if inner.is_empty() {
        return Ok(false);
    }
    let m = archive::find(&members, &inner).ok_or_else(|| ApiError::not_found(t!("elemento non trovato nell'archivio", "item not found in the archive")))?;
    transfer::send_command(out, archive::cat(&file, m), &inner, m.size, m.mtime, inline)?;
    Ok(true)
}

fn prefs_file(user: &User) -> PathBuf {
    crate::var_dir().join("prefs").join(format!("{}.json", user.name.to_lowercase().replace(['/', '.'], "_")))
}

fn read_prefs(user: &User) -> Value {
    std::fs::read(prefs_file(user)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(json!({}))
}

fn prefs(req: &Request, out: &mut impl Write, user: &User) -> Result<(), ApiError> {
    if req.method != "POST" {
        return reply(out, &read_prefs(user));
    }
    let value: Value = req.json()?;
    let text = serde_json::to_vec(&value).map_err(|e| ApiError::bad_request(e.to_string()))?;
    if text.len() > 256 * 1024 {
        return Err(ApiError::bad_request(t!("preferenze troppo grandi", "preferences too large")));
    }
    let file = prefs_file(user);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // two saves at once each write their own file, the last rename wins
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &file)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    reply(out, &json!({ "ok": true }))
}

#[derive(Deserialize)]
struct Paths {
    paths: Vec<String>,
}

#[derive(serde::Deserialize)]
struct Renames {
    /// [old name, new name] of items of the folder `path`
    pairs: Vec<(String, String)>,
}

fn as_user(req: &Request, out: &mut impl Write, user: &User, shares: &[Share], conns: &[crate::remote::Conn]) -> Result<(), ApiError> {
    let path_param = |name: &str| -> Result<PathBuf, ApiError> { Ok(shares::resolve(shares, req.require(name)?)?.real) };
    match req.route.as_str() {
        "shares" => reply(out, &shares_info(user, shares)),
        "list" => {
            let r = shares::resolve(shares, req.require("path")?)?;
            if let Some((_, inner, members)) = in_archive(&r.real)? {
                if !archive::is_dir(&members, &inner) {
                    return Err(ApiError::bad_request(t!("non è una cartella", "not a folder")));
                }
                let (files, dirs, bytes) = archive::usage(&members, &inner);
                let total = json!({ "files": files, "dirs": dirs, "bytes": bytes });
                return reply(out, &json!({ "entries": archive::children(&members, &inner), "writable": false, "space": null, "recycle": false, "inner": inner, "total": total }));
            }
            let listing = fsops::list(&r.real)?;
            let space = fsops::space(&r.real).map(|(free, total)| json!({"free": free, "total": total}));
            reply(
                out,
                &json!({ "entries": listing.entries, "writable": listing.writable, "space": space, "recycle": r.share.recycle, "users": listing.users, "groups": listing.groups }),
            )
        }
        "stat" => {
            let real = path_param("path")?;
            if let Some((file, inner, members)) = in_archive(&real)?
                && !inner.is_empty()
            {
                let m = archive::find(&members, &inner);
                let name = inner.rsplit('/').next().unwrap_or_default();
                let archive_name = file.file_name().unwrap_or_default().to_string_lossy();
                return reply(out, &json!({ "name": name, "kind": if m.is_some() { "f" } else { "d" }, "size": m.map_or(0, |m| m.size), "mtime": m.map_or(0, |m| m.mtime), "mode": m.map_or(0o755, |m| m.mode), "owner": archive_name, "group": "", "archive": true }));
            }
            reply(out, &fsops::details(&real)?)
        }
        "media" => {
            let real = path_param("path")?;
            // inside an archive there is no file to read: nothing to tell
            if in_archive(&real)?.is_some_and(|(_, inner, _)| !inner.is_empty()) {
                return reply(out, &json!({}));
            }
            reply(out, &crate::media::describe(&real))
        }
        "facts" => {
            // the pixels and lengths of a folder's pictures, films and songs, as they come
            let dir = path_param("path")?;
            if archive::locate(&dir).is_some() {
                return Err(ApiError::bad_request(t!("non dentro un archivio", "not inside an archive")));
            }
            let mut names: Vec<String> = std::fs::read_dir(&dir)?
                .flatten()
                .filter(|i| i.file_type().is_ok_and(|t| t.is_file()))
                .filter_map(|i| i.file_name().into_string().ok())
                .filter(|n| !crate::fsops::is_system_name(n))
                .collect();
            names.sort();
            crate::cgi::head(out, 200, &[("Content-Type", "application/x-ndjson"), ("X-Accel-Buffering", "no")])?;
            for name in names {
                if let Some(f) = crate::media::facts(&dir.join(&name)) {
                    let mut f = f;
                    f["name"] = json!(name);
                    if writeln!(out, "{f}").and_then(|_| out.flush()).is_err() {
                        break;
                    }
                }
            }
            Ok(())
        }
        "checksum" => {
            let real = path_param("path")?;
            // the archive itself is a file like any other; what is inside it is not
            if archive::locate(&real).is_some_and(|(_, inner)| !inner.is_empty()) {
                return Err(ApiError::bad_request(t!("il checksum non si calcola dentro un archivio", "a checksum is not computed inside an archive")));
            }
            crate::checksum::send(out, &real, req.require("algo")?)
        }
        "compare" => {
            let a = shares::resolve(shares, req.require("a")?)?.real;
            let b = shares::resolve(shares, req.require("b")?)?.real;
            if archive::locate(&a).is_some() || archive::locate(&b).is_some() {
                return Err(ApiError::bad_request(t!("dentro un archivio non si sincronizza", "nothing is synchronized inside an archive")));
            }
            crate::compare::send(out, &a, &b)
        }
        "duplicates" => {
            let root = path_param("path")?;
            if archive::locate(&root).is_some() {
                return Err(ApiError::bad_request(t!("i duplicati non si cercano dentro un archivio", "duplicates are not looked for inside an archive")));
            }
            let min = req.param("min").and_then(|m| m.parse().ok()).unwrap_or(1);
            crate::dupes::send(out, &root, req.param("by").unwrap_or("content"), min)
        }
        "usage" => {
            method(req, "POST")?;
            let body: Paths = req.json()?;
            if body.paths.first().is_some_and(|p| crate::remote::split(p).is_some()) {
                return crate::remote::api::usage(out, conns, &body.paths);
            }
            let paths = body.paths.iter().map(|p| Ok(shares::resolve(shares, p)?.real)).collect::<Result<Vec<_>, ApiError>>()?;
            // folders inside an archive are counted from its listing
            if let [one] = paths.as_slice()
                && let Some((_, inner, members)) = in_archive(one)?
                && !inner.is_empty()
            {
                let (files, dirs, bytes) = archive::usage(&members, &inner);
                return reply(out, &json!({ "bytes": bytes, "files": files, "dirs": dirs + 1, "unreadable": 0, "partial": false }));
            }
            reply(out, &fsops::usage(&paths, Duration::from_secs(25)))
        }
        "space" => {
            let r = shares::resolve(shares, req.require("path")?)?;
            if in_archive(&r.real)?.is_some() {
                return Err(ApiError::bad_request(t!("l'analisi dello spazio non va dentro un archivio", "space analysis does not work inside an archive")));
            }
            reply(out, &space::analyse(&r.real, &r.share.path, Duration::from_secs(40)))
        }
        "mkdir" => {
            method(req, "POST")?;
            let dir = path_param("path")?;
            let name = req.require("name")?;
            if req.param("parents") == Some("1") {
                // folder uploads: the whole relative path, created as needed
                std::fs::create_dir_all(nested(&dir, name)?)?;
            } else {
                new_name(&dir, name)?;
                fsops::mkdir(&dir.join(name))?;
            }
            reply(out, &json!({ "ok": true }))
        }
        "rename" => {
            method(req, "POST")?;
            let r = shares::resolve(shares, req.require("path")?)?;
            if r.is_root() {
                return Err(ApiError::bad_request(t!("una cartella condivisa si rinomina dal Pannello di controllo", "a shared folder is renamed in Control Panel")));
            }
            let name = req.require("name")?;
            new_name(r.real.parent().unwrap_or(&r.real), name)?;
            let target = r.real.with_file_name(name);
            fsops::rename(&r.real, &target)?;
            reply(out, &json!({ "ok": true }))
        }
        "renames" => {
            method(req, "POST")?;
            let r = shares::resolve(shares, req.require("path")?)?;
            if archive::locate(&r.real).is_some() {
                return Err(ApiError::bad_request(t!("qui non si può rinominare", "nothing can be renamed here")));
            }
            let body: Renames = req.json()?;
            reply(out, &json!({ "results": fsops::rename_many(&r.real, &body.pairs) }))
        }
        "search" => {
            let root = path_param("path")?;
            if archive::locate(&root).is_some() {
                return Err(ApiError::bad_request(t!("la ricerca nelle sottocartelle non funziona dentro un archivio", "subfolder search does not work inside an archive")));
            }
            let q = req.param("q").unwrap_or("");
            let advanced = req.param("adv") == Some("1");
            let pattern = match req.param("mode") {
                Some("regex") if !q.trim().is_empty() => fsops::Pattern::regex(q)?,
                _ if advanced && q.trim().is_empty() => fsops::Pattern::all(),
                Some("glob") if !q.contains(['*', '?']) => fsops::Pattern::new(&format!("*{}*", q.trim())),
                _ => fsops::Pattern::new(req.require("q")?),
            };
            let num = |k: &str| req.param(k).and_then(|v| v.parse::<i64>().ok());
            let more = if advanced {
                fsops::Criteria {
                    text: req.param("text").and_then(fsops::Criteria::text),
                    text_max: num("tmax").map_or(16 << 20, |m| (m.clamp(1, 1024) as u64) << 20),
                    min: num("min").map(|v| v.max(0) as u64),
                    max: num("max").map(|v| v.max(0) as u64),
                    after: num("after"),
                    before: num("before"),
                    kind: match req.param("kind") {
                        Some("f") => Some('f'),
                        Some("d") => Some('d'),
                        _ => None,
                    },
                    exts: req.param("ext").map(|e| e.split([',', ' ', ';']).map(|x| x.trim().trim_start_matches("*.").trim_start_matches('.').to_lowercase()).filter(|x| !x.is_empty()).collect()).unwrap_or_default(),
                    skip: req.param("skip").map(|e| e.split([',', ';']).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default(),
                }
            } else {
                fsops::Criteria::default()
            };
            let files_only = req.param("files") == Some("1");
            // the flat view lists a whole tree: more rows than a search
            let limit = req.param("limit").and_then(|l| l.parse().ok()).unwrap_or(2000).min(if files_only { 50000 } else { 10000 });
            let budget = req.param("budget").and_then(|b| b.parse().ok()).unwrap_or(15u64).clamp(1, 60);
            reply(out, &fsops::search(&root, &pattern, limit, Duration::from_secs(budget), files_only, &more))
        }
        "download" => {
            if let Some(list) = req.param("paths") {
                let paths: Vec<String> = serde_json::from_str(list).map_err(|_| ApiError::bad_request("paths"))?;
                if paths.is_empty() {
                    return Err(ApiError::bad_request("paths"));
                }
                let real = paths.iter().map(|p| Ok(shares::resolve(shares, p)?.real)).collect::<Result<Vec<_>, ApiError>>()?;
                if real.len() == 1 && send_member(out, &real[0], false)? {
                    return Ok(());
                }
                if real.len() == 1 && std::fs::metadata(&real[0]).is_ok_and(|m| m.is_file()) {
                    return transfer::send_file(out, req, &real[0], false);
                }
                let name = match real.as_slice() {
                    [one] => one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    many => many[0]
                        .parent()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "download".into()),
                };
                if req.param("format") == Some("tar") {
                    return transfer::send_tar(out, &real, &format!("{name}.tar"));
                }
                return transfer::send_zip(out, &real, &format!("{name}.zip"));
            }
            let real = path_param("path")?;
            if send_member(out, &real, false)? {
                return Ok(());
            }
            transfer::send_file(out, req, &real, false)
        }
        "view" => {
            let real = path_param("path")?;
            if send_member(out, &real, true)? {
                return Ok(());
            }
            transfer::send_file(out, req, &real, true)
        }
        "thumb" => {
            let file = path_param("path")?;
            let thumb = fsops::thumbnail(&file, req.param("size") == Some("big")).ok_or_else(|| ApiError::not_found(t!("nessuna miniatura", "no thumbnail")))?;
            let data = std::fs::read(thumb)?;
            let length = data.len().to_string();
            write!(
                out,
                "Status: 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {length}\r\nCache-Control: private, max-age=86400\r\n\r\n"
            )?;
            out.write_all(&data)?;
            Ok(())
        }
        "text" => {
            // the first part of a text file, for the preview
            let path = path_param("path")?;
            let mut buf = Vec::new();
            use std::io::Read;
            let size = match in_archive(&path)? {
                Some((file, inner, members)) if !inner.is_empty() => {
                    let m = archive::find(&members, &inner).ok_or_else(|| ApiError::not_found(t!("elemento non trovato nell'archivio", "item not found in the archive")))?;
                    let mut child = archive::cat(&file, m).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn()?;
                    child.stdout.take().unwrap().take(512 * 1024).read_to_end(&mut buf)?;
                    let _ = child.kill();
                    let _ = child.wait();
                    m.size
                }
                _ => {
                    std::fs::File::open(&path)?.take(512 * 1024).read_to_end(&mut buf)?;
                    std::fs::metadata(&path)?.len()
                }
            };
            let binary = buf.iter().take(8192).any(|&b| b == 0);
            reply(out, &json!({ "text": if binary { String::new() } else { String::from_utf8_lossy(&buf).into_owned() }, "binary": binary, "size": size, "truncated": size > buf.len() as u64 }))
        }
        "edit" => {
            let path = path_param("path")?;
            if in_archive(&path)?.is_some_and(|(_, inner, _)| !inner.is_empty()) {
                return Err(ApiError::bad_request(t!("dentro un archivio si legge soltanto", "inside an archive it is read-only")));
            }
            crate::edit::open(out, &path)
        }
        "edit/save" => {
            method(req, "POST")?;
            let path = path_param("path")?;
            let text = crate::edit::body(req)?;
            crate::edit::save(out, &path, &text, req.param("stamp").unwrap_or_default(), req.param("force") == Some("1"))
        }
        "upload" => {
            method(req, "POST")?;
            let dir = path_param("dir")?;
            let name = req.require("name")?;
            new_name(&dir, name)?;
            reply(out, &transfer::upload(req, &dir, name)?)
        }
        "upload/abort" => {
            method(req, "POST")?;
            let dir = path_param("dir")?;
            let name = req.require("name")?;
            shares::valid_name(name)?;
            let id = transfer::upload_id(req)?;
            let _ = std::fs::remove_file(transfer::LocalUpload::new(&dir, name, &id).part());
            reply(out, &json!({ "ok": true }))
        }
        "empties" => {
            // which of these subfolders show nothing: their arrow goes (details view)
            method(req, "POST")?;
            let dir = path_param("path")?;
            #[derive(Deserialize)]
            struct Ask {
                names: Vec<String>,
                #[serde(default)]
                hidden: bool,
            }
            let ask: Ask = req.json()?;
            let empty: Vec<&String> = ask
                .names
                .iter()
                .take(500)
                .filter(|n| shares::valid_name(n).is_ok())
                .filter(|n| {
                    let p = dir.join(n);
                    std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) && !fsops::has_children(&p, ask.hidden)
                })
                .collect();
            reply(out, &json!({ "empty": empty }))
        }
        "exists" => {
            // which of these names are taken in a folder: the upload asks before sending
            method(req, "POST")?;
            let dir = path_param("path")?;
            let names: Vec<String> = req.json()?;
            let taken: Vec<Value> = names
                .iter()
                .filter(|n| shares::valid_name(n).is_ok())
                .filter_map(|n| {
                    let m = std::fs::symlink_metadata(dir.join(n)).ok()?;
                    use std::os::unix::fs::MetadataExt;
                    Some(json!({ "name": n, "size": m.len(), "mtime": m.mtime(), "dir": m.is_dir(), "ino": m.ino().to_string() }))
                })
                .collect();
            // the names of an upload are adapted before it starts (destname.js)
            reply(out, &json!({ "taken": taken, "windows": crate::destname::refuses(&dir, &[]) }))
        }
        _ => Err(ApiError::not_found(format!("no route {}", req.route))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_folders_for_uploads() {
        let dir = Path::new("/volume1/Foto");
        assert_eq!(nested(dir, "2024").unwrap(), dir.join("2024"));
        assert_eq!(nested(dir, "2024/Mare/giorno 1").unwrap(), dir.join("2024/Mare/giorno 1"));
        for bad in ["", "/2024", "2024/", "a//b", "a/../b", "..", "./a", "a/.", "a/ /b", "a/b\0c"] {
            assert!(nested(dir, bad).is_err(), "{bad:?}");
        }
        assert!(nested(dir, &format!("a/{}", "x".repeat(256))).is_err());
    }
}
